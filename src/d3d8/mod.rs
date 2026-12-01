//! Direct3D 8 implemented on Metal.
//!
//! The game's renderer (`D3DDrv.dll`) imports only `d3d8!Direct3DCreate8`
//! and reaches everything else through COM vtables. The layers are:
//!
//! - `com_api`: the guest-visible interfaces (`IDirect3D8`,
//!   `IDirect3DDevice8`, textures, buffers, surfaces), registered as host
//!   methods and built on `win32::com`;
//! - `device`, `resources`, `caps`: the host object model, usable directly
//!   from Rust;
//! - `shadergen`, `vs`: Metal shaders generated from fixed-function state
//!   and translated from vs.1.x bytecode;
//! - `gpu`: the Metal device and caches of compiled state.
//!
//! # Presentation
//!
//! A device renders into its own back buffer texture. `Present` draws the
//! back buffer, through the device and display gamma ramps, into the next
//! drawable of the `CAMetalLayer` of the device window, sized to the back
//! buffer (Core Animation scales it to the window). The layer is the one
//! the source installed with [`set_layer_source`] reports for that
//! window; without one `Present` only ends the frame.
//! Observers registered with [`on_present`] see every presented frame.
//!
//! Display modes come from the Win32 display settings: the adapter lists
//! the modes `EnumDisplaySettings` lists, and a full-screen device switches
//! the display mode as Windows does.

pub mod caps;
pub mod com_api;
pub mod device;
pub mod format;
pub mod gpu;
pub mod resources;
pub mod shadergen;
pub mod types;
pub mod vs;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::{Arc, Mutex, OnceLock};

use objc2::rc::Retained;
use objc2_quartz_core::CAMetalLayer;

use crate::win32::table::HostTable;

pub fn register(table: &mut HostTable) {
    com_api::register(table);
}

/// Reports an unsupported feature on stderr the first time it is used.
pub fn log_once(what: &str) {
    static SEEN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let mut seen = SEEN.get_or_init(Default::default).lock().unwrap();
    if seen.insert(what.to_string()) {
        eprintln!("d3d8: unimplemented: {what}");
    }
}

struct Layer {
    layer: Retained<CAMetalLayer>,
    /// Found through the layer source, which then decides when it goes
    /// away; a layer attached with `attach_layer` stays until
    /// [`detach_layer`].
    from_source: bool,
}

// The layer is only used to obtain drawables, which Core Animation allows
// from any thread.
unsafe impl Send for Layer {}

fn layers() -> &'static Mutex<HashMap<u32, Layer>> {
    static LAYERS: OnceLock<Mutex<HashMap<u32, Layer>>> = OnceLock::new();
    LAYERS.get_or_init(Default::default)
}

/// Makes `layer` (a `CAMetalLayer *`) the presentation target of the
/// window `hwnd` until [`detach_layer`], whatever the layer source
/// reports: a window without a window system behind it. The layer is
/// retained and configured for the Metal device (BGRA8 drawables);
/// `Present` sizes its drawables to the back buffer.
///
/// # Safety
/// `layer` must point to a live `CAMetalLayer`.
#[cfg(test)]
pub unsafe fn attach_layer(hwnd: u32, layer: *mut c_void) -> bool {
    unsafe { insert_layer(hwnd, layer, false) }
}

/// # Safety
/// `layer` must point to a live `CAMetalLayer`.
unsafe fn insert_layer(hwnd: u32, layer: *mut c_void, from_source: bool) -> bool {
    let Some(layer) = (unsafe { Retained::retain(layer.cast::<CAMetalLayer>()) }) else { return false };
    let Some(gpu) = gpu::Gpu::shared() else { return false };
    layer.setDevice(Some(&gpu.device));
    layer.setPixelFormat(gpu::COLOR_FORMAT);
    layer.setFramebufferOnly(true);
    layers().lock().unwrap().insert(hwnd, Layer { layer, from_source });
    true
}

/// Stops presenting to the layer of `hwnd`.
pub fn detach_layer(hwnd: u32) {
    layers().lock().unwrap().remove(&hwnd);
    presented_sizes().lock().unwrap().remove(&hwnd);
}

/// Finds the `CAMetalLayer *` showing a window, once the window has one.
pub type LayerSource = Box<dyn Fn(u32) -> Option<*mut c_void> + Send + Sync>;

fn layer_source() -> &'static Mutex<Option<LayerSource>> {
    static SOURCE: OnceLock<Mutex<Option<LayerSource>>> = OnceLock::new();
    SOURCE.get_or_init(Default::default)
}

/// Lets devices find the layer of their window by themselves: at every
/// `Present` a device whose window has no explicitly attached layer asks
/// `source`, and a layer the source no longer reports (the window was
/// destroyed) is detached.
pub fn set_layer_source(source: LayerSource) {
    *layer_source().lock().unwrap() = Some(source);
}

/// Called when the window system resized the layer of `hwnd` (it resets
/// the drawable size to the new client area): devices presenting there
/// size the drawable back to their back buffer, which Core Animation
/// scales to the window.
pub fn window_resized(hwnd: u32) {
    let layer = layers().lock().unwrap().get(&hwnd).map(|l| l.layer.clone());
    let Some(layer) = layer else { return };
    let size = presented_sizes().lock().unwrap().get(&hwnd).copied();
    if let Some((width, height)) = size {
        fit_drawable(&layer, width, height);
    }
}

/// Back buffer size last presented to each window.
fn presented_sizes() -> &'static Mutex<HashMap<u32, (u32, u32)>> {
    static SIZES: OnceLock<Mutex<HashMap<u32, (u32, u32)>>> = OnceLock::new();
    SIZES.get_or_init(Default::default)
}

/// Makes the layer's drawables `width`×`height` pixels.
fn fit_drawable(layer: &CAMetalLayer, width: u32, height: u32) {
    let size = layer.drawableSize();
    if size.width as u32 != width || size.height as u32 != height {
        layer.setDrawableSize(objc2_core_foundation::CGSize::new(f64::from(width), f64::from(height)));
    }
}

/// Runs after every `Present`, with the device that presented.
pub type PresentObserver = Box<dyn Fn(&device::Device) + Send + Sync>;

fn observers() -> &'static Mutex<Vec<Arc<PresentObserver>>> {
    static OBSERVERS: OnceLock<Mutex<Vec<Arc<PresentObserver>>>> = OnceLock::new();
    OBSERVERS.get_or_init(Default::default)
}

/// Registers `observer`, called on the presenting thread after each frame
/// was handed to the GPU (it may read the back buffer back).
pub fn on_present(observer: PresentObserver) {
    observers().lock().unwrap().push(Arc::new(observer));
}

fn notify_present(device: &device::Device) {
    let list: Vec<Arc<PresentObserver>> = observers().lock().unwrap().clone();
    for observer in list {
        observer(device);
    }
}

/// The layer `hwnd` presents to, with its drawables sized to the back
/// buffer: the one attached for `hwnd`, else the one the layer source
/// reports for it. A window without a layer of its own presents nowhere;
/// it never borrows another window's layer.
fn present_layer(hwnd: u32, width: u32, height: u32) -> Option<Retained<CAMetalLayer>> {
    let current = layers().lock().unwrap().get(&hwnd).map(|l| (Retained::as_ptr(&l.layer) as *mut c_void, l.from_source));
    let managed = current.is_none_or(|(_, from_source)| from_source);
    let source = if managed { layer_source().lock().unwrap().as_ref().map(|source| source(hwnd)) } else { None };
    if let Some(found) = source {
        let attached = current.map(|(layer, _)| layer);
        match found {
            // SAFETY: the source reports live layers.
            Some(layer) if attached != Some(layer) => _ = unsafe { insert_layer(hwnd, layer, true) },
            Some(_) => {}
            None if attached.is_some() => detach_layer(hwnd),
            None => {}
        }
    }
    let layer = layers().lock().unwrap().get(&hwnd).map(|l| l.layer.clone())?;
    presented_sizes().lock().unwrap().insert(hwnd, (width, height));
    fit_drawable(&layer, width, height);
    Some(layer)
}
