//! Display modes offered to the guest and the mapping from the guest
//! screen to the real display.
//!
//! The real display is never reconfigured. A guest "mode change" only
//! changes the size of the guest screen; [`ScreenMap`] then scales it to
//! fit the display.

use std::sync::{Mutex, OnceLock};

use objc2_core_graphics::{CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayMode, CGMainDisplayID};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DisplayMode {
    pub width: u32,
    pub height: u32,
    pub bits: u32,
    /// Hz.
    pub refresh: u32,
}

/// Used when no display can be queried.
const FALLBACK: DisplayMode = DisplayMode { width: 1024, height: 768, bits: 32, refresh: 60 };

/// Classic 4:3, 5:4 and 16:9 sizes games of the era expect.
const CLASSIC: [(u32, u32); 13] = [
    (640, 480),
    (800, 600),
    (1024, 768),
    (1152, 864),
    (1280, 720),
    (1280, 960),
    (1280, 1024),
    (1360, 768),
    (1366, 768),
    (1600, 900),
    (1600, 1200),
    (1920, 1080),
    (1920, 1200),
];

/// The main display in points, as the guest desktop.
pub fn native_mode() -> DisplayMode {
    static NATIVE: OnceLock<DisplayMode> = OnceLock::new();
    *NATIVE.get_or_init(|| {
        let id = CGMainDisplayID();
        let bounds = CGDisplayBounds(id);
        let (width, height) = (bounds.size.width.round() as u32, bounds.size.height.round() as u32);
        if width < 320 || height < 200 {
            return FALLBACK;
        }
        let mode = CGDisplayCopyDisplayMode(id);
        let refresh = CGDisplayMode::refresh_rate(mode.as_deref()).round() as u32;
        DisplayMode { width, height, bits: 32, refresh: if refresh == 0 { 60 } else { refresh } }
    })
}

/// Every mode the guest may pick: the classic sizes that fit the display
/// and the display itself, at 16 and 32 bits, smallest first.
pub fn modes() -> Vec<DisplayMode> {
    modes_for(native_mode())
}

pub fn modes_for(native: DisplayMode) -> Vec<DisplayMode> {
    let mut sizes: Vec<(u32, u32)> =
        CLASSIC.iter().copied().filter(|&(w, h)| w <= native.width && h <= native.height).collect();
    sizes.push((native.width, native.height));
    sizes.sort();
    sizes.dedup();
    let mut out = Vec::new();
    for (width, height) in sizes {
        for bits in [16, 32] {
            out.push(DisplayMode { width, height, bits, refresh: native.refresh });
        }
    }
    out
}

/// Guest screen to display: `display = offset + guest * scale`, in points
/// from the top-left of the main display.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScreenMap {
    pub scale: f64,
    pub offset_x: f64,
    pub offset_y: f64,
    /// Guest screen size.
    pub width: u32,
    pub height: u32,
}

impl ScreenMap {
    /// Fits a `width`×`height` guest screen into `native`, keeping its
    /// aspect ratio.
    pub fn fit(width: u32, height: u32, native: DisplayMode) -> ScreenMap {
        let (w, h) = (f64::from(width.max(1)), f64::from(height.max(1)));
        let (nw, nh) = (f64::from(native.width), f64::from(native.height));
        let scale = (nw / w).min(nh / h);
        ScreenMap { scale, offset_x: (nw - w * scale) / 2.0, offset_y: (nh - h * scale) / 2.0, width, height }
    }

    pub fn identity(native: DisplayMode) -> ScreenMap {
        ScreenMap { scale: 1.0, offset_x: 0.0, offset_y: 0.0, width: native.width, height: native.height }
    }

    pub fn to_display(&self, x: f64, y: f64) -> (f64, f64) {
        (self.offset_x + x * self.scale, self.offset_y + y * self.scale)
    }

    pub fn to_guest(&self, x: f64, y: f64) -> (f64, f64) {
        ((x - self.offset_x) / self.scale, (y - self.offset_y) / self.scale)
    }
}

fn map_cell() -> &'static Mutex<Option<ScreenMap>> {
    static MAP: OnceLock<Mutex<Option<ScreenMap>>> = OnceLock::new();
    MAP.get_or_init(Default::default)
}

/// The current guest screen mapping.
pub fn screen_map() -> ScreenMap {
    map_cell().lock().unwrap().unwrap_or_else(|| ScreenMap::identity(native_mode()))
}

/// Sets the guest screen size; the native size restores the identity map.
pub fn set_guest_screen(width: u32, height: u32) {
    let native = native_mode();
    let map = if width == native.width && height == native.height {
        ScreenMap::identity(native)
    } else {
        ScreenMap::fit(width, height, native)
    };
    *map_cell().lock().unwrap() = Some(map);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_list_fits_the_display() {
        let native = DisplayMode { width: 1512, height: 982, bits: 32, refresh: 120 };
        let modes = modes_for(native);
        assert!(modes.contains(&DisplayMode { width: 640, height: 480, bits: 16, refresh: 120 }));
        assert!(modes.contains(&DisplayMode { width: 1512, height: 982, bits: 32, refresh: 120 }));
        assert!(!modes.iter().any(|m| m.width == 1600));
        assert!(modes.windows(2).all(|p| (p[0].width, p[0].height, p[0].bits) < (p[1].width, p[1].height, p[1].bits)));
    }

    #[test]
    fn screen_map_letterboxes() {
        let native = DisplayMode { width: 1600, height: 1000, bits: 32, refresh: 60 };
        let map = ScreenMap::fit(800, 600, native);
        assert!((map.scale - 1000.0 / 600.0).abs() < 1e-9);
        assert_eq!(map.to_display(0.0, 0.0), ((1600.0 - 800.0 * map.scale) / 2.0, 0.0));
        let (x, y) = map.to_guest(map.to_display(123.0, 456.0).0, map.to_display(123.0, 456.0).1);
        assert!((x - 123.0).abs() < 1e-9 && (y - 456.0).abs() < 1e-9);
    }
}
