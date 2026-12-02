//! The macOS side of windowing: real windows, input, cursor, alerts and
//! the clipboard.
//!
//! # Threading
//!
//! AppKit only runs on the process main thread, while guest code runs on
//! other threads. [`run`] turns the main thread into the AppKit event loop
//! and starts the guest on a new thread. Guest threads never touch AppKit:
//! every request in this module is queued to the main thread (through the
//! main dispatch queue) and returns without waiting, except the few that
//! need an answer ([`message_box`], the clipboard). The main thread turns
//! `NSEvent`s and window notifications into [`HostEvent`]s in a shared
//! queue that guest threads drain ([`drain_events`]) from their message
//! loops. The main thread never waits for a guest thread, so the two sides
//! cannot deadlock.
//!
//! Without [`run`] (tests, command-line tools) the backend is inactive:
//! requests are ignored and no event ever arrives, so the Win32 layer
//! works headless.
//!
//! # Coordinates
//!
//! Requests and events use guest coordinates: pixels of the guest screen,
//! origin at the top-left. In windowed modes one guest pixel is one point
//! of the main display. When the guest switches to a display mode smaller
//! than the real display, the guest screen is scaled uniformly to fit the
//! display and centred ([`display::ScreenMap`]).

// Parts of this API (window numbers, presented frame counts, client
// sizes) only serve tools and tests.
#![allow(dead_code)]

pub mod display;
pub mod keymap;
pub mod script;
pub mod surface;

mod appkit;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

pub use keymap::Key;

/// Input and window notifications from the host, in guest coordinates.
#[derive(Clone, Debug, PartialEq)]
pub enum HostEvent {
    Key {
        hwnd: u32,
        key: Key,
        down: bool,
        /// Auto-repeat of a key already down.
        repeat: bool,
        /// Text the key produces with the current macOS layout.
        text: String,
    },
    /// The pointer moved; `x`/`y` are client coordinates of `hwnd`,
    /// `dx`/`dy` the raw motion (still reported while the cursor is
    /// captured).
    MouseMove { hwnd: u32, x: f64, y: f64, dx: f64, dy: f64 },
    /// `button`: 0 left, 1 right, 2 middle, 3 and 4 the extra buttons.
    MouseButton { hwnd: u32, button: u8, down: bool, x: f64, y: f64 },
    /// `delta` in `WHEEL_DELTA` units (120 per notch), positive away from
    /// the user.
    Wheel { hwnd: u32, delta: i32, x: f64, y: f64 },
    /// The user resized the window: new client size.
    Resized { hwnd: u32, width: u32, height: u32 },
    /// The user moved the window: new client origin on the guest screen.
    Moved { hwnd: u32, x: i32, y: i32 },
    /// The window became (or stopped being) the key window.
    Focus { hwnd: u32, active: bool },
    /// The close button was pressed.
    Close { hwnd: u32 },
    /// The user brought the application back (Dock icon, Command-Tab)
    /// while this window was minimised: restore it, as a click on its
    /// taskbar button does on Windows.
    Restore { hwnd: u32 },
}

/// What a top-level guest window looks like on the host.
#[derive(Clone, Debug, PartialEq)]
pub struct WindowSpec {
    pub hwnd: u32,
    pub title: String,
    /// Client area on the guest screen.
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    /// Has a title bar.
    pub caption: bool,
    /// Has a sizing border.
    pub resizable: bool,
    pub visible: bool,
    /// Minimised by the guest: hidden on the host until the user brings
    /// the application back.
    pub minimized: bool,
    /// Covers the whole guest screen without a caption: shown borderless
    /// over the whole display.
    pub fullscreen: bool,
}

/// Look of a message box.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlertStyle {
    Informational,
    Warning,
    Critical,
}

static ACTIVE: AtomicBool = AtomicBool::new(false);

fn events() -> &'static Mutex<VecDeque<HostEvent>> {
    static EVENTS: OnceLock<Mutex<VecDeque<HostEvent>>> = OnceLock::new();
    EVENTS.get_or_init(Default::default)
}

/// Whether the AppKit backend is running.
pub fn is_active() -> bool {
    ACTIVE.load(Ordering::Acquire)
}

pub(crate) fn push_event(event: HostEvent) {
    events().lock().unwrap().push_back(event);
}

/// Takes every pending host event.
pub fn drain_events() -> Vec<HostEvent> {
    if !is_active() {
        return Vec::new();
    }
    events().lock().unwrap().drain(..).collect()
}

/// Runs `guest` on a new thread and the AppKit event loop on this one,
/// which must be the process main thread. The process exits with the
/// guest's result when it returns.
pub fn run(guest: impl FnOnce() -> i32 + Send + 'static) -> ! {
    appkit::run(guest)
}

/// The guest window keyboard input goes to (the key window).
pub fn input_window() -> Option<u32> {
    if is_active() { appkit::input_window() } else { None }
}

/// Creates, updates or hides the host window of a top-level guest window.
pub fn sync_window(spec: WindowSpec) {
    if is_active() {
        appkit::sync_window(spec);
    }
}

pub fn destroy_window(hwnd: u32) {
    if is_active() {
        appkit::destroy_window(hwnd);
    }
}

/// Makes the window the key window and brings the application forward.
pub fn activate_window(hwnd: u32) {
    if is_active() {
        appkit::activate_window(hwnd);
    }
}

/// Shows GDI output in the window's client area: `pixels` are
/// `0x00RRGGBB`, top row first, `width * height` of them. Ignored once a
/// renderer has taken the window's Metal layer.
pub fn present(hwnd: u32, width: u32, height: u32, pixels: Vec<u32>) {
    if is_active() && pixels.len() == (width as usize) * (height as usize) && width > 0 && height > 0 {
        appkit::present(hwnd, width, height, pixels);
    }
}

/// Shows or hides the mouse cursor over the application.
pub fn set_cursor_visible(visible: bool) {
    if is_active() {
        appkit::set_cursor_visible(visible);
    }
}

/// Detaches the cursor from mouse motion (mouse-look): the cursor stays
/// put and only raw motion is reported.
pub fn set_mouse_captured(captured: bool) {
    if is_active() {
        appkit::set_mouse_captured(captured);
    }
}

/// Moves the real cursor to a guest screen position.
pub fn warp_cursor(x: i32, y: i32) {
    if is_active() {
        appkit::warp_cursor(x, y);
    }
}

/// The real cursor position on the guest screen.
pub fn cursor_position() -> Option<(f64, f64)> {
    if is_active() { Some(appkit::cursor_position()) } else { None }
}

/// Shows a modal alert and returns the index of the button pressed, or
/// `None` without a backend.
pub fn message_box(text: &str, caption: &str, buttons: &[&str], style: AlertStyle) -> Option<usize> {
    if is_active() { appkit::message_box(text, caption, buttons, style) } else { None }
}

/// Text on the system clipboard, or `None` without a backend.
pub fn clipboard_text() -> Option<String> {
    if is_active() { appkit::clipboard_text() } else { None }
}

pub fn set_clipboard_text(text: &str) {
    if is_active() {
        appkit::set_clipboard_text(text.to_string());
    }
}

/// The window server's number for a guest window's host window (what
/// `screencapture -l` takes).
pub fn window_number(hwnd: u32) -> Option<i64> {
    if is_active() { appkit::window_number(hwnd) } else { None }
}

/// How many GDI frames the host has shown in a window.
pub fn presented_frames(hwnd: u32) -> u32 {
    if is_active() { appkit::presented_frames(hwnd) } else { 0 }
}

/// Releases the cursor and closes every window; called before exiting.
pub fn shutdown() {
    if is_active() {
        appkit::shutdown();
    }
}
