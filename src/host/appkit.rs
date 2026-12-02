//! AppKit implementation of the host window backend. Everything touching
//! AppKit runs on the main thread; the public functions of `host` queue
//! work here through the main dispatch queue.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::Ordering;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use dispatch2::DispatchQueue;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSAlert, NSAlertStyle, NSApplication, NSApplicationActivationPolicy, NSApplicationDelegate,
    NSApplicationPresentationOptions, NSBackingStoreType, NSCursor, NSEvent, NSEventMask, NSEventType, NSPasteboard,
    NSPasteboardTypeString, NSResponder, NSRunningApplication, NSView, NSWindow, NSWindowDelegate, NSWindowStyleMask,
    NSWorkspace, NSWorkspaceApplicationKey, NSWorkspaceDidActivateApplicationNotification,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGAssociateMouseAndMouseCursorPosition, CGBitmapInfo, CGColor, CGColorRenderingIntent, CGColorSpace,
    CGDataProvider, CGEvent, CGEventSource, CGEventSourceStateID, CGEventType, CGImage, CGImageAlphaInfo,
    CGImageByteOrderInfo, CGWarpMouseCursorPosition,
};
use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSNotification, NSObject, NSObjectProtocol, NSString};
use objc2_quartz_core::{CALayer, CAMetalLayer, CATransaction, kCAFilterNearest, kCAGravityResize};

use super::display::{self, ScreenMap};
use super::surface::{self, LayerInfo};
use super::{ACTIVE, AlertStyle, HostEvent, WindowSpec, keymap, push_event};

define_class!(
    /// A window that can become key even without a title bar.
    #[unsafe(super(NSWindow, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "XiiiRecompWindow"]
    struct GameWindow;

    impl GameWindow {
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key_window(&self) -> bool {
            true
        }

        #[unsafe(method(canBecomeMainWindow))]
        fn can_become_main_window(&self) -> bool {
            true
        }
    }
);

struct DelegateIvars {
    hwnd: u32,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "XiiiRecompWindowDelegate"]
    #[ivars = DelegateIvars]
    struct WindowDelegate;

    unsafe impl NSObjectProtocol for WindowDelegate {}

    unsafe impl NSWindowDelegate for WindowDelegate {
        #[unsafe(method(windowShouldClose:))]
        fn window_should_close(&self, _sender: &NSWindow) -> bool {
            push_event(HostEvent::Close { hwnd: self.ivars().hwnd });
            false
        }

        #[unsafe(method(windowDidResize:))]
        fn window_did_resize(&self, _notification: &NSNotification) {
            window_changed(self.ivars().hwnd, true);
        }

        #[unsafe(method(windowDidMove:))]
        fn window_did_move(&self, _notification: &NSNotification) {
            window_changed(self.ivars().hwnd, false);
        }

        #[unsafe(method(windowDidBecomeKey:))]
        fn window_did_become_key(&self, _notification: &NSNotification) {
            focus_changed(self.ivars().hwnd, true);
        }

        #[unsafe(method(windowDidResignKey:))]
        fn window_did_resign_key(&self, _notification: &NSNotification) {
            focus_changed(self.ivars().hwnd, false);
        }
    }
);

impl WindowDelegate {
    fn new(mtm: MainThreadMarker, hwnd: u32) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(DelegateIvars { hwnd });
        unsafe { msg_send![super(this), init] }
    }
}

define_class!(
    /// Follows the application's activation: which application takes the
    /// front, and the game coming back (Dock click, Command-Tab).
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "XiiiRecompAppDelegate"]
    struct AppDelegate;

    unsafe impl NSObjectProtocol for AppDelegate {}

    unsafe impl NSApplicationDelegate for AppDelegate {
        #[unsafe(method(applicationDidBecomeActive:))]
        fn application_did_become_active(&self, _notification: &NSNotification) {
            println!("xiii-recomp: the game is the active application ({}; {})", uptime(), last_user_input());
            WAS_ACTIVE.set(true);
            update_presentation(mtm());
            // AppKit picks the key window once the activation is complete.
            DispatchQueue::main().exec_async(bring_back);
        }

        #[unsafe(method(applicationDidResignActive:))]
        fn application_did_resign_active(&self, _notification: &NSNotification) {
            println!("xiii-recomp: the game is no longer the active application ({})", uptime());
        }

        /// A click on the Dock icon (or `open`) while the game runs.
        #[unsafe(method(applicationShouldHandleReopen:hasVisibleWindows:))]
        fn application_should_handle_reopen(&self, _app: &NSApplication, _visible: bool) -> bool {
            println!("xiii-recomp: the game was reopened (Dock icon) ({})", uptime());
            bring_back();
            false
        }
    }

    impl AppDelegate {
        #[unsafe(method(workspaceDidActivateApplication:))]
        fn workspace_did_activate_application(&self, notification: &NSNotification) {
            let app = notification.userInfo().and_then(|info| info.objectForKey(unsafe { NSWorkspaceApplicationKey }));
            let app = app.and_then(|a| a.downcast::<NSRunningApplication>().ok());
            if let Some(app) = app
                && app.processIdentifier() != std::process::id() as i32
            {
                println!(
                    "xiii-recomp: {} became the active application ({}; {})",
                    describe_app(&app),
                    uptime(),
                    last_user_input()
                );
            }
        }
    }
);

impl AppDelegate {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        unsafe { msg_send![super(this), init] }
    }
}

/// "Finder (com.apple.finder, pid 512)".
fn describe_app(app: &NSRunningApplication) -> String {
    let name = app.localizedName().map_or_else(|| "an application".to_string(), |n| n.to_string());
    match app.bundleIdentifier() {
        Some(id) => format!("{name} ({id}, pid {})", app.processIdentifier()),
        None => format!("{name} (pid {})", app.processIdentifier()),
    }
}

/// What to do when the user brings the game back to the front.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Comeback {
    /// A window is visible and has the keyboard: nothing.
    Nothing,
    /// A visible window is not key: make it key.
    MakeKey(u32),
    /// Every window is minimised: ask the guest to restore one.
    Restore(u32),
}

/// Per window: guest handle, visible on the host, key, minimised by the
/// guest. The most recent window (highest handle) is preferred.
fn comeback(windows: &[(u32, bool, bool, bool)]) -> Comeback {
    if windows.iter().any(|&(_, visible, key, _)| visible && key) {
        return Comeback::Nothing;
    }
    if let Some(&(hwnd, ..)) = windows.iter().filter(|w| w.1).max_by_key(|w| w.0) {
        return Comeback::MakeKey(hwnd);
    }
    match windows.iter().filter(|w| w.3).max_by_key(|w| w.0) {
        Some(&(hwnd, ..)) => Comeback::Restore(hwnd),
        None => Comeback::Nothing,
    }
}

/// Shows the game again when the user comes back to it (Dock icon,
/// Command-Tab, `open`). The engine minimises its full-screen window when
/// it loses the focus; on Windows the taskbar button brings it back, here
/// the guest is asked to restore it, which shows and activates it.
fn bring_back() {
    let windows: Vec<(u32, bool, bool, bool)> = WINDOWS.with_borrow(|windows| {
        windows.iter().map(|(&h, w)| (h, w.window.isVisible(), w.window.isKeyWindow(), w.spec.minimized)).collect()
    });
    match comeback(&windows) {
        Comeback::Nothing => {}
        Comeback::MakeKey(hwnd) => {
            let window = WINDOWS.with_borrow(|windows| windows.get(&hwnd).map(|w| w.window.clone()));
            if let Some(window) = window {
                println!("xiii-recomp: window {hwnd:#x} takes the keyboard again");
                window.makeKeyAndOrderFront(None);
            }
        }
        Comeback::Restore(hwnd) => {
            println!("xiii-recomp: window {hwnd:#x} restored (the game was brought back) ({})", uptime());
            push_event(HostEvent::Restore { hwnd });
        }
    }
}

/// "12.3 s": time since the host started, for the activation lines of the
/// log (which otherwise has no times).
fn uptime() -> String {
    format!("{:.1} s", START.get_or_init(Instant::now).elapsed().as_secs_f64())
}

static START: OnceLock<Instant> = OnceLock::new();

/// "last click 0.2 s ago, last key 3.1 s ago": when the user last clicked
/// or typed anywhere, to tell an application switch the user made from
/// one the system made.
fn last_user_input() -> String {
    let since =
        |kind: CGEventType| CGEventSource::seconds_since_last_event_type(CGEventSourceStateID::HIDSystemState, kind);
    let click = [CGEventType::LeftMouseDown, CGEventType::RightMouseDown, CGEventType::OtherMouseDown]
        .into_iter()
        .map(since)
        .fold(f64::INFINITY, f64::min);
    format!("last click {click:.1} s ago, last key {:.1} s ago", since(CGEventType::KeyDown))
}

/// The application in front, described for the log.
fn frontmost_app() -> String {
    NSWorkspace::sharedWorkspace().frontmostApplication().map_or_else(|| "none".to_string(), |app| describe_app(&app))
}

/// A guest window on the host.
struct HostWindow {
    window: Retained<GameWindow>,
    view: Retained<NSView>,
    _root: Retained<CALayer>,
    metal: Retained<CAMetalLayer>,
    gdi: Retained<CALayer>,
    _delegate: Retained<WindowDelegate>,
    spec: WindowSpec,
    /// Client area inside the content view, top-left origin, points.
    client: CGRect,
    /// Points per guest pixel.
    scale: f64,
}

thread_local! {
    static WINDOWS: RefCell<HashMap<u32, HostWindow>> = RefCell::new(HashMap::new());
    /// Set while the host itself moves or resizes a window.
    static SUPPRESS: Cell<bool> = const { Cell::new(false) };
    static CURSOR_HIDDEN: Cell<bool> = const { Cell::new(false) };
    static CAPTURED: Cell<bool> = const { Cell::new(false) };
    /// Device-dependent modifier bits of the last `flagsChanged` event.
    static MODIFIERS: Cell<usize> = const { Cell::new(0) };
    /// GDI frames shown per window.
    static PRESENTED: RefCell<HashMap<u32, u32>> = RefCell::new(HashMap::new());
    /// The application delegate (AppKit holds it weakly).
    static APP_DELEGATE: RefCell<Option<Retained<AppDelegate>>> = const { RefCell::new(None) };
    /// The game has been the active application at least once.
    static WAS_ACTIVE: Cell<bool> = const { Cell::new(false) };
}

fn mtm() -> MainThreadMarker {
    MainThreadMarker::new().expect("AppKit work must run on the main thread")
}

/// Runs `f` on the main thread without waiting.
fn on_main(f: impl FnOnce(MainThreadMarker) + Send + 'static) {
    match MainThreadMarker::new() {
        Some(mtm) => f(mtm),
        None => DispatchQueue::main().exec_async(move || f(mtm())),
    }
}

/// Runs `f` on the main thread and waits for its result.
fn on_main_sync<R: Send>(f: impl FnOnce(MainThreadMarker) -> R + Send) -> R {
    match MainThreadMarker::new() {
        Some(mtm) => f(mtm),
        None => {
            let mut result = None;
            DispatchQueue::main().exec_sync(|| result = Some(f(mtm())));
            result.expect("main queue ran the block")
        }
    }
}

pub fn run(guest: impl FnOnce() -> i32 + Send + 'static) -> ! {
    let mtm = MainThreadMarker::new().expect("host::run must be called on the main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    let delegate = AppDelegate::new(mtm);
    app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    unsafe {
        NSWorkspace::sharedWorkspace().notificationCenter().addObserver_selector_name_object(
            &delegate,
            objc2::sel!(workspaceDidActivateApplication:),
            Some(NSWorkspaceDidActivateApplicationNotification),
            None,
        );
    }
    APP_DELEGATE.set(Some(delegate));
    START.get_or_init(Instant::now);
    app.finishLaunching();
    println!("xiii-recomp: application started (in front: {})", frontmost_app());
    ACTIVE.store(true, Ordering::Release);
    std::thread::Builder::new()
        .name("guest".into())
        .stack_size(16 << 20)
        .spawn(move || {
            let code = guest();
            super::shutdown();
            std::process::exit(code)
        })
        .expect("starting the guest thread");
    loop {
        autoreleasepool(|_| {
            let event = app.nextEventMatchingMask_untilDate_inMode_dequeue(
                NSEventMask::Any,
                Some(&NSDate::distantFuture()),
                unsafe { NSDefaultRunLoopMode },
                true,
            );
            if let Some(event) = event
                && !handle_event(&event)
            {
                app.sendEvent(&event);
            }
        });
    }
}

/// The guest window an event belongs to.
fn window_of(event: &NSEvent) -> Option<u32> {
    let number = event.windowNumber();
    if number == 0 {
        return None;
    }
    WINDOWS.with_borrow(|windows| windows.iter().find(|(_, w)| w.window.windowNumber() == number).map(|(h, _)| *h))
}

/// The guest window behind an AppKit window.
fn window_of_ns(window: &NSWindow) -> Option<u32> {
    let number = window.windowNumber();
    WINDOWS.with_borrow(|windows| windows.iter().find(|(_, w)| w.window.windowNumber() == number).map(|(h, _)| *h))
}

/// Client coordinates (guest pixels) of a mouse event in `hwnd`.
fn client_point(hwnd: u32, event: &NSEvent) -> Option<(f64, f64)> {
    WINDOWS.with_borrow(|windows| {
        let w = windows.get(&hwnd)?;
        let p = w.view.convertPoint_fromView(event.locationInWindow(), None);
        let height = w.view.bounds().size.height;
        let (x, y) = (p.x, height - p.y);
        Some(((x - w.client.origin.x) / w.scale, (y - w.client.origin.y) / w.scale))
    })
}

/// Device-dependent modifier bits (IOKit `NX_DEVICE*KEYMASK`).
fn modifier_bit(code: u16) -> usize {
    match code {
        0x3B => 0x0001,
        0x38 => 0x0002,
        0x3C => 0x0004,
        0x37 => 0x0008,
        0x36 => 0x0010,
        0x3A => 0x0020,
        0x3D => 0x0040,
        0x3E => 0x2000,
        _ => 0,
    }
}

/// Turns AppKit input into host events; returns whether the event was
/// consumed (key events are, so AppKit does not beep).
fn handle_event(event: &NSEvent) -> bool {
    let kind = event.r#type();
    let Some(hwnd) = window_of(event) else { return false };
    match kind {
        NSEventType::KeyDown | NSEventType::KeyUp => {
            if let Some(key) = keymap::from_mac(event.keyCode()) {
                let text = if kind == NSEventType::KeyDown {
                    event.characters().map(|s| s.to_string()).unwrap_or_default()
                } else {
                    String::new()
                };
                push_event(HostEvent::Key {
                    hwnd,
                    key,
                    down: kind == NSEventType::KeyDown,
                    repeat: kind == NSEventType::KeyDown && event.isARepeat(),
                    text,
                });
            }
            true
        }
        NSEventType::FlagsChanged => {
            let code = event.keyCode();
            let flags = event.modifierFlags();
            if let Some(key) = keymap::from_mac(code) {
                if code == 0x39 {
                    // Caps lock reports its toggled state: send a full press.
                    for down in [true, false] {
                        push_event(HostEvent::Key { hwnd, key, down, repeat: false, text: String::new() });
                    }
                } else {
                    let bit = modifier_bit(code);
                    let now = flags.0 & 0xFFFF;
                    let before = MODIFIERS.get();
                    let down = if bit != 0 { now & bit != 0 } else { before & bit == 0 };
                    MODIFIERS.set(now);
                    push_event(HostEvent::Key { hwnd, key, down, repeat: false, text: String::new() });
                }
            }
            true
        }
        NSEventType::MouseMoved
        | NSEventType::LeftMouseDragged
        | NSEventType::RightMouseDragged
        | NSEventType::OtherMouseDragged => {
            if let Some((x, y)) = client_point(hwnd, event) {
                push_event(HostEvent::MouseMove { hwnd, x, y, dx: event.deltaX(), dy: event.deltaY() });
            }
            false
        }
        NSEventType::LeftMouseDown
        | NSEventType::LeftMouseUp
        | NSEventType::RightMouseDown
        | NSEventType::RightMouseUp
        | NSEventType::OtherMouseDown
        | NSEventType::OtherMouseUp => {
            let down = matches!(
                kind,
                NSEventType::LeftMouseDown | NSEventType::RightMouseDown | NSEventType::OtherMouseDown
            );
            let button = match kind {
                NSEventType::LeftMouseDown | NSEventType::LeftMouseUp => 0,
                NSEventType::RightMouseDown | NSEventType::RightMouseUp => 1,
                _ => match event.buttonNumber() {
                    2 => 2,
                    3 => 3,
                    4 => 4,
                    _ => return false,
                },
            };
            if let Some((x, y)) = client_point(hwnd, event) {
                push_event(HostEvent::MouseButton { hwnd, button, down, x, y });
            }
            false
        }
        NSEventType::ScrollWheel => {
            let delta = if event.hasPreciseScrollingDeltas() {
                event.scrollingDeltaY() * 12.0
            } else {
                event.deltaY() * 120.0
            };
            let delta = delta.round() as i32;
            if delta != 0
                && let Some((x, y)) = client_point(hwnd, event)
            {
                push_event(HostEvent::Wheel { hwnd, delta, x, y });
            }
            false
        }
        _ => false,
    }
}

/// Reports a user move or resize of a window.
fn window_changed(hwnd: u32, resized: bool) {
    if SUPPRESS.get() {
        return;
    }
    let event = WINDOWS.with_borrow_mut(|windows| {
        let w = windows.get_mut(&hwnd)?;
        if !w.spec.visible {
            return None;
        }
        if w.spec.fullscreen {
            // Nobody moves or resizes a frameless window covering the
            // display: a change is the window server applying a frame it
            // computed earlier (for the window while it was hidden). The
            // window goes back over the display.
            let (content, _) = placement(&w.spec, &display::screen_map());
            let frame = w.window.frameRectForContentRect(content);
            if w.window.frame() != frame {
                println!("xiii-recomp: window {hwnd:#x} was moved off the display; put back");
                SUPPRESS.set(true);
                w.window.setFrame_display(frame, true);
                SUPPRESS.set(false);
            }
            return None;
        }
        let bounds = w.view.bounds();
        if resized {
            w.client = CGRect::new(CGPoint::new(0.0, 0.0), bounds.size);
            layout_layers(w);
            let width = (bounds.size.width / w.scale).round().max(1.0) as u32;
            let height = (bounds.size.height / w.scale).round().max(1.0) as u32;
            w.spec.width = width;
            w.spec.height = height;
            Some(HostEvent::Resized { hwnd, width, height })
        } else {
            let frame = w.window.contentRectForFrameRect(w.window.frame());
            let top = f64::from(display::native_mode().height) - (frame.origin.y + frame.size.height);
            let (x, y) = display::screen_map().to_guest(frame.origin.x, top);
            let (x, y) = (x.round() as i32, y.round() as i32);
            w.spec.x = x;
            w.spec.y = y;
            Some(HostEvent::Moved { hwnd, x, y })
        }
    });
    if let Some(event) = event {
        if let HostEvent::Resized { width, height, .. } = event {
            surface::notify_resize(hwnd, width, height);
        }
        push_event(event);
    }
}

fn focus_changed(hwnd: u32, active: bool) {
    if !active {
        // AppKit resigns and restores the key window around style changes
        // and when another window is ordered out; only a loss that lasts
        // past the current event is reported.
        // A window the guest hid or minimised itself loses the key status
        // too; the guest already knows, and telling it the focus left would
        // make it react to its own action (the engine, which minimises its
        // window on a focus loss, would leave full screen and minimise
        // again right after being restored).
        DispatchQueue::main().exec_async(move || {
            let state =
                WINDOWS.with_borrow(|windows| windows.get(&hwnd).map(|w| (w.window.isKeyWindow(), w.spec.visible)));
            if state == Some((false, true)) {
                // The game may pause while it is in the background; say why.
                let app = NSApplication::sharedApplication(mtm());
                let other = app.keyWindow().and_then(|k| window_of_ns(&k));
                println!(
                    "xiii-recomp: window {hwnd:#x} lost the keyboard focus ({}) ({})",
                    match other {
                        _ if !app.isActive() => format!("another application is active: {}", frontmost_app()),
                        Some(h) => format!("window {h:#x} has it"),
                        None => "no window has it".to_string(),
                    },
                    uptime()
                );
                // Focus that moved to another of the game's windows stays
                // with the game: the mouse stays captured.
                let app_keeps_focus = app.isActive() && other.is_some();
                report_focus(hwnd, false, app_keeps_focus);
            }
        });
        return;
    }
    report_focus(hwnd, true, true);
}

fn report_focus(hwnd: u32, active: bool, app_active: bool) {
    if CAPTURED.get() {
        // Give the cursor back while another application is in front, and
        // take it again over the game's window when the game comes back.
        if active {
            park_cursor_in_key_window();
        }
        CGAssociateMouseAndMouseCursorPosition(!app_active);
    }
    push_event(HostEvent::Focus { hwnd, active });
}

/// Positions the Metal and GDI layers over the client area and updates
/// the drawable size.
fn layout_layers(w: &mut HostWindow) {
    CATransaction::begin();
    CATransaction::setDisableActions(true);
    let backing = w.window.backingScaleFactor();
    w.metal.setFrame(w.client);
    w.metal.setContentsScale(backing);
    let drawable = CGSize::new(
        (w.client.size.width * backing).round().max(1.0),
        (w.client.size.height * backing).round().max(1.0),
    );
    w.metal.setDrawableSize(drawable);
    w.gdi.setFrame(w.client);
    CATransaction::commit();
    let mut layers = surface::layers().lock().unwrap();
    let info = layers.entry(w.spec.hwnd).or_insert_with(LayerInfo::default);
    info.layer = Retained::as_ptr(&w.metal) as usize;
    info.client = (w.spec.width, w.spec.height);
    info.drawable = (drawable.width as u32, drawable.height as u32);
}

fn style_mask(spec: &WindowSpec) -> NSWindowStyleMask {
    if spec.fullscreen || !spec.caption {
        return NSWindowStyleMask::Borderless;
    }
    let mut mask = NSWindowStyleMask::Titled | NSWindowStyleMask::Closable | NSWindowStyleMask::Miniaturizable;
    if spec.resizable {
        mask |= NSWindowStyleMask::Resizable;
    }
    mask
}

/// Content rectangle (Cocoa coordinates) and client rectangle inside it
/// (top-left origin) for a spec.
fn placement(spec: &WindowSpec, map: &ScreenMap) -> (CGRect, CGRect) {
    let native = display::native_mode();
    let screen_h = f64::from(native.height);
    let (cx, cy) = map.to_display(f64::from(spec.x), f64::from(spec.y));
    let (cw, ch) = (f64::from(spec.width) * map.scale, f64::from(spec.height) * map.scale);
    if spec.fullscreen {
        let content = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(f64::from(native.width), screen_h));
        (content, CGRect::new(CGPoint::new(cx, cy), CGSize::new(cw, ch)))
    } else {
        let content = CGRect::new(CGPoint::new(cx, screen_h - cy - ch), CGSize::new(cw, ch));
        (content, CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(cw, ch)))
    }
}

/// Hides the Dock and the menu bar while a window covers the display. The
/// options only take effect while the game is the active application, and
/// changing them from the background brings the game back to the front
/// (seen when the engine minimises its window after the user switched
/// away): they are applied only while active, again on becoming active,
/// and only when they change.
fn update_presentation(mtm: MainThreadMarker) {
    let fullscreen = WINDOWS.with_borrow(|windows| windows.values().any(|w| w.spec.visible && w.spec.fullscreen));
    let options = if fullscreen {
        NSApplicationPresentationOptions::HideDock | NSApplicationPresentationOptions::HideMenuBar
    } else {
        NSApplicationPresentationOptions::Default
    };
    let app = NSApplication::sharedApplication(mtm);
    if app.isActive() && app.presentationOptions() != options {
        app.setPresentationOptions(options);
    }
}

/// Whether a window the guest shows asks for the game to come to the
/// front. Only until the game has once been the active application: from
/// then on only the user brings it back (as Windows keeps a background
/// process's windows from taking the foreground). And never while it is
/// already active: repeated requests from a game LaunchServices has just
/// activated were followed, in about half the starts, by the application
/// that was in front before (whatever launched it, or the one the user was
/// in) taking the front back.
fn should_request_activation(active: bool, was_active: bool) -> bool {
    !active && !was_active
}

fn bring_forward(mtm: MainThreadMarker) {
    let app = NSApplication::sharedApplication(mtm);
    if should_request_activation(app.isActive(), WAS_ACTIVE.get()) {
        request_activation(&app);
    }
}

/// The user moved to another application: the game's windows stay behind
/// it until the user comes back.
fn in_background(mtm: MainThreadMarker) -> bool {
    !NSApplication::sharedApplication(mtm).isActive() && WAS_ACTIVE.get()
}

#[allow(deprecated)]
fn request_activation(app: &NSApplication) {
    if app.isActive() {
        return;
    }
    println!("xiii-recomp: asking to become the active application (in front: {})", frontmost_app());
    // `activate` needs macOS 14; the bundle runs on 13. From 14 on this is
    // the same cooperative request.
    app.activateIgnoringOtherApps(true);
}

fn create_window(mtm: MainThreadMarker, spec: &WindowSpec, content: CGRect) -> HostWindow {
    let style = style_mask(spec);
    let window: Retained<GameWindow> = unsafe {
        msg_send![
            GameWindow::alloc(mtm),
            initWithContentRect: content,
            styleMask: style,
            backing: NSBackingStoreType::Buffered,
            defer: false
        ]
    };
    unsafe { window.setReleasedWhenClosed(false) };
    window.setAcceptsMouseMovedEvents(true);
    let view = NSView::initWithFrame(NSView::alloc(mtm), CGRect::new(CGPoint::new(0.0, 0.0), content.size));
    let root = CALayer::new();
    root.setGeometryFlipped(true);
    root.setBackgroundColor(Some(&CGColor::new_generic_rgb(0.0, 0.0, 0.0, 1.0)));
    view.setLayer(Some(&root));
    view.setWantsLayer(true);
    let metal = CAMetalLayer::new();
    metal.setOpaque(true);
    let gdi = CALayer::new();
    gdi.setContentsGravity(unsafe { kCAGravityResize });
    gdi.setMagnificationFilter(unsafe { kCAFilterNearest });
    root.addSublayer(&metal);
    root.addSublayer(&gdi);
    window.setContentView(Some(&view));
    let delegate = WindowDelegate::new(mtm, spec.hwnd);
    window.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    HostWindow {
        window,
        view,
        _root: root,
        metal,
        gdi,
        _delegate: delegate,
        spec: spec.clone(),
        client: CGRect::default(),
        scale: 1.0,
    }
}

pub fn sync_window(spec: WindowSpec) {
    on_main(move |mtm| {
        let map = display::screen_map();
        let (content, client) = placement(&spec, &map);
        let created = WINDOWS.with_borrow_mut(|windows| {
            let mut created = false;
            let w = windows.entry(spec.hwnd).or_insert_with(|| {
                created = true;
                create_window(mtm, &spec, content)
            });
            if spec.minimized && !created {
                // Windows parks a minimised window far off the screen; the
                // window server would clamp that position and report the
                // clamp later as a move. The window keeps the frame it had
                // and is only hidden.
                if w.window.isVisible() {
                    println!("xiii-recomp: window {:#x} minimised ({})", spec.hwnd, uptime());
                }
                w.spec.visible = false;
                w.spec.minimized = true;
                SUPPRESS.set(true);
                w.window.orderOut(None);
                SUPPRESS.set(false);
                return false;
            }
            let resized = w.spec.width != spec.width || w.spec.height != spec.height || created;
            if spec.fullscreen != w.spec.fullscreen || (created && spec.fullscreen) {
                let native = display::native_mode();
                println!(
                    "xiii-recomp: window {:#x} {}",
                    spec.hwnd,
                    if spec.fullscreen {
                        format!("covers the display ({}x{} points, frameless)", native.width, native.height)
                    } else {
                        "left full screen".to_string()
                    }
                );
            }
            // AppKit reports the moves and resizes made here (including the
            // constraint applied when the window is ordered front) through
            // the delegate, synchronously and while the table is borrowed.
            SUPPRESS.set(true);
            // A style change (a borderless window for full screen) makes
            // AppKit resign the key window; the window stays key for the
            // guest, so it is made key again below.
            let was_key = w.window.isKeyWindow();
            w.window.setStyleMask(style_mask(&spec));
            w.window.setTitle(&NSString::from_str(&spec.title));
            let frame = w.window.frameRectForContentRect(content);
            w.window.setFrame_display(frame, true);
            w.view.setFrame(CGRect::new(CGPoint::new(0.0, 0.0), content.size));
            w.client = client;
            w.scale = map.scale;
            w.spec = spec.clone();
            layout_layers(w);
            if resized {
                surface::notify_resize(spec.hwnd, spec.width, spec.height);
            }
            if spec.visible {
                if !w.window.isVisible() {
                    if in_background(mtm) {
                        // Not over the application the user is working in.
                        println!("xiii-recomp: window {:#x} shown behind the active application", spec.hwnd);
                        w.window.orderBack(None);
                    } else {
                        println!("xiii-recomp: window {:#x} shown", spec.hwnd);
                        w.window.makeKeyAndOrderFront(None);
                    }
                    created = true;
                } else if was_key && !w.window.isKeyWindow() {
                    w.window.makeKeyWindow();
                }
            } else {
                if w.window.isVisible() {
                    println!("xiii-recomp: window {:#x} hidden", spec.hwnd);
                }
                w.window.orderOut(None);
            }
            SUPPRESS.set(false);
            created && spec.visible
        });
        if created {
            bring_forward(mtm);
        }
        update_presentation(mtm);
    });
}

pub fn destroy_window(hwnd: u32) {
    on_main(move |mtm| {
        let removed = WINDOWS.with_borrow_mut(|windows| windows.remove(&hwnd));
        if let Some(w) = removed {
            if w.window.isVisible() {
                println!("xiii-recomp: window {hwnd:#x} closed");
            }
            w.window.setDelegate(None);
            w.window.orderOut(None);
        }
        surface::layers().lock().unwrap().remove(&hwnd);
        PENDING_FRAMES.get_or_init(Default::default).lock().unwrap().remove(&hwnd);
        update_presentation(mtm);
    });
}

pub fn activate_window(hwnd: u32) {
    on_main(move |mtm| {
        // Ordered front outside the borrow: the delegate may report a move.
        let window = WINDOWS.with_borrow(|windows| windows.get(&hwnd).filter(|w| w.spec.visible).map(|w| w.window.clone()));
        if let Some(window) = window {
            if in_background(mtm) {
                // Becomes key when the user brings the game back.
                return;
            }
            window.makeKeyAndOrderFront(None);
            bring_forward(mtm);
        }
    });
}

pub fn hide_gdi_layer(hwnd: u32) {
    if !super::is_active() {
        return;
    }
    on_main(move |_| {
        WINDOWS.with_borrow(|windows| {
            if let Some(w) = windows.get(&hwnd) {
                w.gdi.setHidden(true);
            }
        });
    });
}

struct Frame {
    width: u32,
    height: u32,
    pixels: Vec<u32>,
}

static PENDING_FRAMES: OnceLock<Mutex<HashMap<u32, Frame>>> = OnceLock::new();

unsafe extern "C-unwind" fn release_pixels(info: *mut c_void, _data: NonNull<c_void>, _size: usize) {
    drop(unsafe { Box::from_raw(info.cast::<Vec<u32>>()) });
}

fn image_from_pixels(frame: Frame) -> Option<objc2_core_foundation::CFRetained<CGImage>> {
    let pixels = Box::new(frame.pixels);
    let size = pixels.len() * 4;
    let data = pixels.as_ptr().cast::<c_void>();
    let info = Box::into_raw(pixels).cast::<c_void>();
    let provider = unsafe { CGDataProvider::with_data(info, data, size, Some(release_pixels)) }?;
    let space = CGColorSpace::new_device_rgb()?;
    let bitmap_info = CGBitmapInfo(CGImageByteOrderInfo::Order32Little.0 | CGImageAlphaInfo::NoneSkipFirst.0);
    unsafe {
        CGImage::new(
            frame.width as usize,
            frame.height as usize,
            8,
            32,
            frame.width as usize * 4,
            Some(&space),
            bitmap_info,
            Some(&provider),
            std::ptr::null(),
            false,
            CGColorRenderingIntent::RenderingIntentDefault,
        )
    }
}

pub fn present(hwnd: u32, width: u32, height: u32, pixels: Vec<u32>) {
    let pending = PENDING_FRAMES.get_or_init(Default::default);
    let first = pending.lock().unwrap().insert(hwnd, Frame { width, height, pixels }).is_none();
    if !first {
        return;
    }
    on_main(move |_| {
        let Some(frame) = PENDING_FRAMES.get_or_init(Default::default).lock().unwrap().remove(&hwnd) else {
            return;
        };
        let claimed = surface::layers().lock().unwrap().get(&hwnd).is_some_and(|i| i.claimed);
        if claimed {
            return;
        }
        let Some(image) = image_from_pixels(frame) else { return };
        WINDOWS.with_borrow(|windows| {
            if let Some(w) = windows.get(&hwnd) {
                CATransaction::begin();
                CATransaction::setDisableActions(true);
                let object: &AnyObject = unsafe { &*(&*image as *const CGImage).cast::<AnyObject>() };
                unsafe { w.gdi.setContents(Some(object)) };
                w.gdi.setHidden(false);
                PRESENTED.with(|p| *p.borrow_mut().entry(hwnd).or_insert(0) += 1);
                CATransaction::commit();
            }
        });
    });
}

pub fn set_cursor_visible(visible: bool) {
    on_main(move |_| {
        if visible && CURSOR_HIDDEN.get() {
            NSCursor::unhide();
            CURSOR_HIDDEN.set(false);
        } else if !visible && !CURSOR_HIDDEN.get() {
            NSCursor::hide();
            CURSOR_HIDDEN.set(true);
        }
    });
}

pub fn set_mouse_captured(captured: bool) {
    on_main(move |_| {
        if CAPTURED.get() != captured {
            CAPTURED.set(captured);
            if captured {
                park_cursor_in_key_window();
            }
            CGAssociateMouseAndMouseCursorPosition(!captured);
            println!("xiii-recomp: mouse {}", if captured { "captured by the game" } else { "released" });
        }
    });
}

/// Puts the real cursor at the centre of the key window. While the cursor
/// is detached from the mouse it stays where it was, and clicks go to
/// whatever is under it: it must be over the game's window, not over the
/// Dock or another application.
/// Runs later on the main thread: focus changes arrive while the window
/// table is borrowed.
fn park_cursor_in_key_window() {
    DispatchQueue::main().exec_async(|| {
        if !CAPTURED.get() {
            return;
        }
        let frame = WINDOWS.with_borrow(|windows| windows.values().find(|w| w.window.isKeyWindow()).map(|w| w.window.frame()));
        if let Some(frame) = frame {
            // Cocoa frames have their origin at the bottom left of the main
            // display, Quartz cursor positions at its top left.
            let screen_h = f64::from(display::native_mode().height);
            let x = frame.origin.x + frame.size.width / 2.0;
            let y = screen_h - (frame.origin.y + frame.size.height / 2.0);
            CGWarpMouseCursorPosition(CGPoint::new(x, y));
        }
    });
}

pub fn warp_cursor(x: i32, y: i32) {
    on_main(move |_| {
        let (dx, dy) = display::screen_map().to_display(f64::from(x), f64::from(y));
        CGWarpMouseCursorPosition(CGPoint::new(dx, dy));
    });
}

pub fn cursor_position() -> (f64, f64) {
    let event = CGEvent::new(None);
    let p = CGEvent::location(event.as_deref());
    display::screen_map().to_guest(p.x, p.y)
}

pub fn message_box(text: &str, caption: &str, buttons: &[&str], style: AlertStyle) -> Option<usize> {
    let text = text.to_string();
    let caption = caption.to_string();
    let buttons: Vec<String> = buttons.iter().map(|b| b.to_string()).collect();
    on_main_sync(move |mtm| {
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str(&caption));
        alert.setInformativeText(&NSString::from_str(&text));
        alert.setAlertStyle(match style {
            AlertStyle::Informational => NSAlertStyle::Informational,
            AlertStyle::Warning => NSAlertStyle::Warning,
            AlertStyle::Critical => NSAlertStyle::Critical,
        });
        for button in &buttons {
            alert.addButtonWithTitle(&NSString::from_str(button));
        }
        let was_captured = CAPTURED.get();
        if was_captured {
            CGAssociateMouseAndMouseCursorPosition(true);
        }
        if CURSOR_HIDDEN.get() {
            NSCursor::unhide();
        }
        // A message box waits for an answer: it comes to the front even
        // when the game is in the background.
        request_activation(&NSApplication::sharedApplication(mtm));
        let response = alert.runModal();
        if CURSOR_HIDDEN.get() {
            NSCursor::hide();
        }
        if was_captured {
            CGAssociateMouseAndMouseCursorPosition(false);
        }
        // NSAlertFirstButtonReturn is 1000.
        let index = (response - 1000).max(0) as usize;
        Some(index.min(buttons.len().saturating_sub(1)))
    })
}

pub fn clipboard_text() -> Option<String> {
    on_main_sync(|_| {
        let board = NSPasteboard::generalPasteboard();
        board.stringForType(unsafe { NSPasteboardTypeString }).map(|s| s.to_string())
    })
}

pub fn set_clipboard_text(text: String) {
    on_main_sync(move |_| {
        let board = NSPasteboard::generalPasteboard();
        board.clearContents();
        board.setString_forType(&NSString::from_str(&text), unsafe { NSPasteboardTypeString });
    });
}

pub fn presented_frames(hwnd: u32) -> u32 {
    on_main_sync(move |_| PRESENTED.with(|p| p.borrow().get(&hwnd).copied().unwrap_or(0)))
}

/// The guest window that receives keyboard input: the key window, or else
/// the most recently created visible one.
pub fn input_window() -> Option<u32> {
    on_main_sync(|_| {
        WINDOWS.with_borrow(|windows| {
            let key = windows.iter().find(|(_, w)| w.window.isKeyWindow()).map(|(h, _)| *h);
            key.or_else(|| windows.iter().filter(|(_, w)| w.window.isVisible()).map(|(h, _)| *h).max())
        })
    })
}

pub fn window_number(hwnd: u32) -> Option<i64> {
    on_main_sync(move |_| WINDOWS.with_borrow(|windows| windows.get(&hwnd).map(|w| w.window.windowNumber() as i64)))
}

pub fn shutdown() {
    on_main_sync(|mtm| {
        if CAPTURED.get() {
            CGAssociateMouseAndMouseCursorPosition(true);
            CAPTURED.set(false);
        }
        if CURSOR_HIDDEN.get() {
            NSCursor::unhide();
            CURSOR_HIDDEN.set(false);
        }
        let windows = WINDOWS.with_borrow_mut(std::mem::take);
        for w in windows.into_values() {
            w.window.setDelegate(None);
            w.window.orderOut(None);
        }
        NSApplication::sharedApplication(mtm).setPresentationOptions(NSApplicationPresentationOptions::Default);
    });
}

#[cfg(test)]
mod tests {
    use objc2_core_foundation::CFRetained;
    use objc2_core_graphics::CGContext;

    use super::*;

    #[test]
    fn coming_back_restores_a_minimised_window_or_gives_the_keyboard_back() {
        // (hwnd, visible, key, minimised)
        assert_eq!(comeback(&[]), Comeback::Nothing);
        assert_eq!(comeback(&[(1, true, true, false), (2, true, false, false)]), Comeback::Nothing);
        assert_eq!(comeback(&[(1, true, false, false), (2, true, false, false)]), Comeback::MakeKey(2));
        assert_eq!(comeback(&[(1, false, false, true), (2, false, false, false)]), Comeback::Restore(1));
        assert_eq!(comeback(&[(1, false, false, true), (3, false, false, true)]), Comeback::Restore(3));
        // A visible window wins over a minimised one.
        assert_eq!(comeback(&[(1, true, false, false), (3, false, false, true)]), Comeback::MakeKey(1));
        // Hidden but not minimised windows (a closed splash) stay hidden.
        assert_eq!(comeback(&[(1, false, false, false)]), Comeback::Nothing);
    }

    #[test]
    fn the_game_asks_for_the_front_only_before_it_was_ever_active() {
        // Launched from a terminal: not active yet, asks.
        assert!(should_request_activation(false, false));
        // Activated by LaunchServices: asking again could hand the front
        // back to the launcher.
        assert!(!should_request_activation(true, false));
        assert!(!should_request_activation(true, true));
        // The user switched to another application: only the user brings
        // the game back.
        assert!(!should_request_activation(false, true));
    }

    unsafe extern "C-unwind" {
        fn CGBitmapContextCreate(
            data: *mut c_void,
            width: usize,
            height: usize,
            bits_per_component: usize,
            bytes_per_row: usize,
            space: Option<&CGColorSpace>,
            info: u32,
        ) -> Option<NonNull<CGContext>>;
    }

    /// GDI frames (`0x00RRGGBB` words) become images with the right
    /// channel order: drawn into an RGBA context, red stays red.
    #[test]
    fn frames_keep_their_colours() {
        let frame = Frame { width: 3, height: 1, pixels: vec![0x00FF_0000, 0x0000_FF00, 0x0000_00FF] };
        let image = image_from_pixels(frame).unwrap();
        let mut out = vec![0u8; 3 * 4];
        let space = CGColorSpace::new_device_rgb().unwrap();
        // kCGImageAlphaPremultipliedLast with the default (big-endian) order.
        let context = unsafe { CGBitmapContextCreate(out.as_mut_ptr().cast(), 3, 1, 8, 12, Some(&space), 1) }.unwrap();
        let context = unsafe { CFRetained::from_raw(context) };
        let rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(3.0, 1.0));
        CGContext::draw_image(Some(&context), rect, Some(&image));
        drop(context);
        assert_eq!(out, vec![255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255]);
    }
}
