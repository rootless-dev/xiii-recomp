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
//! back buffer, scaled and through the gamma ramp, into the next drawable
//! of the `CAMetalLayer` attached to the device window with
//! [`attach_layer`]; without an attached layer it only ends the frame.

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
use std::sync::{Mutex, OnceLock};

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

struct Layer(Retained<CAMetalLayer>);

// The layer is only used to obtain drawables, which Core Animation allows
// from any thread.
unsafe impl Send for Layer {}

fn layers() -> &'static Mutex<HashMap<u32, Layer>> {
    static LAYERS: OnceLock<Mutex<HashMap<u32, Layer>>> = OnceLock::new();
    LAYERS.get_or_init(Default::default)
}

/// Makes `layer` (a `CAMetalLayer *`) the presentation target of the
/// window `hwnd`. The layer is retained and configured for the Metal
/// device (BGRA8 drawables); its drawable size stays under the caller's
/// control.
///
/// # Safety
/// `layer` must point to a live `CAMetalLayer`.
#[allow(dead_code)]
pub unsafe fn attach_layer(hwnd: u32, layer: *mut c_void) -> bool {
    let Some(layer) = (unsafe { Retained::retain(layer.cast::<CAMetalLayer>()) }) else { return false };
    let Some(gpu) = gpu::Gpu::shared() else { return false };
    layer.setDevice(Some(&gpu.device));
    layer.setPixelFormat(gpu::COLOR_FORMAT);
    layer.setFramebufferOnly(true);
    layers().lock().unwrap().insert(hwnd, Layer(layer));
    true
}

/// Stops presenting to the layer of `hwnd`.
#[allow(dead_code)]
pub fn detach_layer(hwnd: u32) {
    layers().lock().unwrap().remove(&hwnd);
}

/// The layer for `hwnd`, or the only attached layer when `hwnd` has none
/// (the game creates its device for the single game window).
fn layer_for(hwnd: u32) -> Option<Retained<CAMetalLayer>> {
    let layers = layers().lock().unwrap();
    if let Some(l) = layers.get(&hwnd) {
        return Some(l.0.clone());
    }
    if layers.len() == 1 {
        return layers.values().next().map(|l| l.0.clone());
    }
    None
}
