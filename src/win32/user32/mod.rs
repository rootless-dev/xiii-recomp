//! USER32: window classes, the window tree, per-thread message queues,
//! input, dialogs, menus and the clipboard.
//!
//! All state lives in [`UserState`] behind `process.ui.user`; the lock is
//! never held while guest code runs (window procedures re-enter USER32).
//! Top-level windows that are shown get a host window (see `crate::host`);
//! everything else is bookkeeping that keeps guest code consistent:
//! controls keep their text, items and check state, dialogs run their
//! dialog procedures, but nothing is drawn natively.

pub mod class;
pub mod consts;
pub mod controls;
pub mod defproc;
pub mod dialog;
pub mod input;
pub mod menu;
pub mod message;
pub mod misc;
pub mod paint;
pub mod resources;
pub mod window;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, VecDeque};
use std::sync::MutexGuard;
use std::time::Instant;

use super::abi::Ctx;
use super::table::HostTable;
use crate::host::display::DisplayMode;
use crate::mem::{Fault, GuestMemory};
pub use consts::*;

pub fn register(t: &mut HostTable) {
    class::register(t);
    window::register(t);
    message::register(t);
    defproc::register(t);
    input::register(t);
    dialog::register(t);
    menu::register(t);
    misc::register(t);
    paint::register(t);
    resources::register(t);
    controls::register(t);
}

/// A Win32 `RECT`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Rect {
        Rect { left, top, right, bottom }
    }

    pub fn width(&self) -> i32 {
        self.right - self.left
    }

    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }

    pub fn is_empty(&self) -> bool {
        self.right <= self.left || self.bottom <= self.top
    }

    pub fn offset(&self, dx: i32, dy: i32) -> Rect {
        Rect::new(self.left + dx, self.top + dy, self.right + dx, self.bottom + dy)
    }

    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }

    pub fn intersect(&self, other: &Rect) -> Rect {
        let r = Rect::new(
            self.left.max(other.left),
            self.top.max(other.top),
            self.right.min(other.right),
            self.bottom.min(other.bottom),
        );
        if r.is_empty() { Rect::default() } else { r }
    }

    pub fn union(&self, other: &Rect) -> Rect {
        if self.is_empty() {
            return *other;
        }
        if other.is_empty() {
            return *self;
        }
        Rect::new(
            self.left.min(other.left),
            self.top.min(other.top),
            self.right.max(other.right),
            self.bottom.max(other.bottom),
        )
    }

    pub fn read(mem: &GuestMemory, addr: u32) -> Result<Rect, Fault> {
        Ok(Rect::new(
            mem.read_u32(addr)? as i32,
            mem.read_u32(addr + 4)? as i32,
            mem.read_u32(addr + 8)? as i32,
            mem.read_u32(addr + 12)? as i32,
        ))
    }

    pub fn write(&self, mem: &GuestMemory, addr: u32) -> Result<(), Fault> {
        super::kernel32::write_u32s(
            mem,
            addr,
            &[self.left as u32, self.top as u32, self.right as u32, self.bottom as u32],
        )
    }
}

/// A queued message (`MSG`, 28 bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Msg {
    pub hwnd: u32,
    pub message: u32,
    pub wparam: u32,
    pub lparam: u32,
    pub time: u32,
    pub pt: (i32, i32),
}

impl Msg {
    pub fn read(mem: &GuestMemory, addr: u32) -> Result<Msg, Fault> {
        Ok(Msg {
            hwnd: mem.read_u32(addr)?,
            message: mem.read_u32(addr + 4)?,
            wparam: mem.read_u32(addr + 8)?,
            lparam: mem.read_u32(addr + 12)?,
            time: mem.read_u32(addr + 16)?,
            pt: (mem.read_u32(addr + 20)? as i32, mem.read_u32(addr + 24)? as i32),
        })
    }

    pub fn write(&self, mem: &GuestMemory, addr: u32) -> Result<(), Fault> {
        super::kernel32::write_u32s(
            mem,
            addr,
            &[self.hwnd, self.message, self.wparam, self.lparam, self.time, self.pt.0 as u32, self.pt.1 as u32],
        )
    }
}

/// A registered window class.
#[derive(Clone, Debug)]
pub struct Class {
    pub atom: u16,
    pub name: String,
    pub instance: u32,
    pub style: u32,
    pub wndproc: u32,
    pub cls_extra: Vec<u8>,
    pub wnd_extra: u32,
    pub icon: u32,
    pub icon_small: u32,
    pub cursor: u32,
    pub background: u32,
    pub menu_name: u32,
    pub unicode: bool,
    /// Predefined by the system (`BUTTON`, `#32770`, ...).
    pub system: bool,
}

/// Bookkeeping kept for the predefined control classes.
#[derive(Clone, Debug, Default)]
pub enum Control {
    #[default]
    None,
    Static {
        image: u32,
    },
    Button {
        check: u32,
        pushed: bool,
    },
    Edit {
        sel: (u32, u32),
        limit: u32,
        modified: bool,
    },
    List {
        items: Vec<(String, u32)>,
        selected: Vec<bool>,
        cursel: i32,
        top: i32,
        /// Combo box drop-down state.
        dropped: bool,
    },
}

/// Dialog state of a window created from a template.
#[derive(Clone, Debug, Default)]
pub struct DialogState {
    pub ended: bool,
    pub result: u32,
    pub def_id: u32,
    pub modal: bool,
}

#[derive(Clone, Debug)]
pub struct Window {
    pub hwnd: u32,
    pub class_atom: u16,
    pub wndproc: u32,
    /// The window procedure expects wide strings.
    pub unicode: bool,
    pub style: u32,
    pub ex_style: u32,
    /// Parent window; the desktop for top-level windows.
    pub parent: u32,
    pub owner: u32,
    /// Control id of a child window (`GWL_ID`).
    pub id: u32,
    pub menu: u32,
    pub instance: u32,
    pub user_data: u32,
    pub extra: Vec<u8>,
    pub text: String,
    /// Window rectangle in the parent's client coordinates.
    pub rect: Rect,
    /// Client rectangle in the parent's client coordinates.
    pub client: Rect,
    pub thread: u32,
    pub props: Vec<(String, u32)>,
    /// Invalid part of the client area, client coordinates.
    pub update: Option<Rect>,
    pub erase: bool,
    /// Children, topmost first.
    pub children: Vec<u32>,
    pub control: Control,
    pub dialog: Option<DialogState>,
    pub font: u32,
    pub icons: [u32; 2],
    /// `WM_DESTROY` was sent.
    pub destroying: bool,
    /// Window rectangle to restore from minimized or maximized.
    pub restore: Option<Rect>,
    /// Has a host window.
    pub hosted: bool,
}

impl Window {
    pub fn visible(&self) -> bool {
        self.style & WS_VISIBLE != 0
    }

    pub fn is_child(&self) -> bool {
        self.style & WS_CHILD != 0
    }

    pub fn client_size(&self) -> (i32, i32) {
        (self.client.width(), self.client.height())
    }
}

/// A message sent to a window of another thread, waiting for its reply.
#[derive(Clone, Copy, Debug)]
pub struct SentMessage {
    pub id: u64,
    pub hwnd: u32,
    pub message: u32,
    pub wparam: u32,
    pub lparam: u32,
    pub unicode: bool,
}

/// Window state changes reported by the host, handled by the thread that
/// owns the window.
#[derive(Clone, Debug, PartialEq)]
pub enum HostAction {
    Resized { hwnd: u32, width: u32, height: u32 },
    Moved { hwnd: u32, x: i32, y: i32 },
    Focus { hwnd: u32, active: bool },
    Close { hwnd: u32 },
    Restore { hwnd: u32 },
}

#[derive(Debug)]
pub struct Queue {
    pub posted: VecDeque<Msg>,
    pub sent: VecDeque<SentMessage>,
    pub host: VecDeque<HostAction>,
    pub quit: Option<u32>,
    /// Key state as seen by messages retrieved so far (`GetKeyState`).
    pub key_state: [u8; 256],
    pub last_time: u32,
    pub last_pos: (i32, i32),
    /// Text produced by recent key presses, by `lParam` and virtual key,
    /// for `TranslateMessage`.
    pub key_text: VecDeque<(u32, u32, String)>,
}

impl Default for Queue {
    fn default() -> Self {
        Queue {
            posted: VecDeque::new(),
            sent: VecDeque::new(),
            host: VecDeque::new(),
            quit: None,
            key_state: [0; 256],
            last_time: 0,
            last_pos: (0, 0),
            key_text: VecDeque::new(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Timer {
    pub hwnd: u32,
    pub id: u32,
    pub thread: u32,
    pub elapse: u32,
    pub next: Instant,
    pub proc_: u32,
}

#[derive(Clone, Debug, Default)]
pub struct MenuItem {
    pub id: u32,
    pub text: String,
    pub flags: u32,
    pub state: u32,
    pub submenu: u32,
    pub data: u32,
}

#[derive(Clone, Debug, Default)]
pub struct Menu {
    pub items: Vec<MenuItem>,
    pub popup: bool,
}

/// What a `HICON`/`HCURSOR` stands for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IconSource {
    System(u32),
    Resource { module: u32, name: String },
}

#[derive(Default)]
pub struct Clipboard {
    pub open: Option<u32>,
    pub owner: u32,
    /// Format -> global memory handle.
    pub data: HashMap<u32, u32>,
    /// Text last published to the host, to tell whether the host changed.
    pub published: Option<String>,
}

/// Input state shared by every thread.
#[derive(Debug)]
pub struct InputState {
    /// Bit 7: down; bit 0: pressed since the last `GetAsyncKeyState`.
    pub async_keys: [u8; 256],
    /// Toggle state of caps/num/scroll lock (bit 0 of `GetKeyState`).
    pub toggles: [bool; 256],
    /// Cursor position on the guest screen.
    pub cursor: (f64, f64),
    pub clip: Option<Rect>,
    pub show_count: i32,
    pub cursor_handle: u32,
    pub capture: u32,
    pub focus: u32,
    pub active: u32,
    /// The host reported the application window as key.
    pub host_focus: bool,
    /// Mouse-look mode currently requested from the host.
    pub host_captured: bool,
    pub cursor_hidden: bool,
    /// Last button press (button, time, position) for double clicks.
    pub last_click: Option<(u8, Instant, (i32, i32), u32)>,
}

impl Default for InputState {
    fn default() -> Self {
        InputState {
            async_keys: [0; 256],
            toggles: [false; 256],
            cursor: (0.0, 0.0),
            clip: None,
            show_count: 0,
            cursor_handle: 0,
            capture: 0,
            focus: 0,
            active: 0,
            host_focus: false,
            host_captured: false,
            cursor_hidden: false,
            last_click: None,
        }
    }
}

pub struct UserState {
    next_handle: u32,
    pub classes: Vec<Class>,
    pub windows: HashMap<u32, Window>,
    pub desktop: u32,
    pub queues: HashMap<u32, Queue>,
    pub replies: HashMap<u64, u32>,
    pub next_send_id: u64,
    pub timers: Vec<Timer>,
    pub atoms: HashMap<String, u16>,
    pub atom_names: HashMap<u16, String>,
    next_atom: u16,
    pub menus: HashMap<u32, Menu>,
    pub icons: HashMap<u32, IconSource>,
    pub clipboard: Clipboard,
    pub input: InputState,
    pub hotkeys: Vec<(u32, u32, u32, u32)>,
    pub defer: HashMap<u32, Vec<(u32, u32, i32, i32, i32, i32, u32)>>,
    /// Current guest display mode.
    pub mode: DisplayMode,
    /// Desktop mode, restored by `ChangeDisplaySettings(NULL)`.
    pub native_mode: DisplayMode,
    /// Thread whose window was last active, for `WM_ACTIVATEAPP`.
    pub active_thread: u32,
    /// Default position for the next `CW_USEDEFAULT` window.
    pub cascade: i32,
}

impl Default for UserState {
    fn default() -> Self {
        let native = crate::host::display::native_mode();
        let mut state = UserState {
            next_handle: 0x0001_0020,
            classes: Vec::new(),
            windows: HashMap::new(),
            desktop: 0,
            queues: HashMap::new(),
            replies: HashMap::new(),
            next_send_id: 1,
            timers: Vec::new(),
            atoms: HashMap::new(),
            atom_names: HashMap::new(),
            next_atom: 0xC000,
            menus: HashMap::new(),
            icons: HashMap::new(),
            clipboard: Clipboard::default(),
            input: InputState::default(),
            hotkeys: Vec::new(),
            defer: HashMap::new(),
            mode: native,
            native_mode: native,
            active_thread: 0,
            cascade: 0,
        };
        state.input.cursor = (f64::from(native.width) / 2.0, f64::from(native.height) / 2.0);
        state.input.cursor_handle = misc::SYSTEM_CURSOR_ARROW;
        state.desktop = state.new_handle();
        let desktop = Window {
            hwnd: state.desktop,
            class_atom: ATOM_DESKTOP,
            wndproc: 0,
            unicode: false,
            style: WS_POPUP | WS_VISIBLE | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
            ex_style: 0,
            parent: 0,
            owner: 0,
            id: 0,
            menu: 0,
            instance: 0,
            user_data: 0,
            extra: Vec::new(),
            text: String::new(),
            rect: Rect::new(0, 0, native.width as i32, native.height as i32),
            client: Rect::new(0, 0, native.width as i32, native.height as i32),
            thread: 0,
            props: Vec::new(),
            update: None,
            erase: false,
            children: Vec::new(),
            control: Control::None,
            dialog: None,
            font: 0,
            icons: [0; 2],
            destroying: false,
            restore: None,
            hosted: false,
        };
        state.windows.insert(state.desktop, desktop);
        state
    }
}

impl UserState {
    /// A new USER handle (windows, menus, icons share one space).
    pub fn new_handle(&mut self) -> u32 {
        let h = self.next_handle;
        self.next_handle += 4;
        h
    }

    pub fn queue(&mut self, thread: u32) -> &mut Queue {
        self.queues.entry(thread).or_default()
    }

    pub fn window(&self, hwnd: u32) -> Option<&Window> {
        self.windows.get(&hwnd)
    }

    pub fn window_mut(&mut self, hwnd: u32) -> Option<&mut Window> {
        self.windows.get_mut(&hwnd)
    }

    /// Adds `name` to the atom table (case-insensitive) and returns its atom.
    pub fn add_atom(&mut self, name: &str) -> u16 {
        let key = name.to_uppercase();
        if let Some(&atom) = self.atoms.get(&key) {
            return atom;
        }
        let atom = self.next_atom;
        self.next_atom = self.next_atom.wrapping_add(1).max(0xC000);
        self.atoms.insert(key, atom);
        self.atom_names.insert(atom, name.to_string());
        atom
    }

    pub fn find_atom(&self, name: &str) -> Option<u16> {
        self.atoms.get(&name.to_uppercase()).copied()
    }

    /// Screen position of the client-area origin of `hwnd`.
    pub fn client_origin(&self, hwnd: u32) -> (i32, i32) {
        let mut x = 0;
        let mut y = 0;
        let mut h = hwnd;
        while let Some(w) = self.windows.get(&h) {
            if h == self.desktop {
                break;
            }
            x += w.client.left;
            y += w.client.top;
            h = w.parent;
        }
        (x, y)
    }

    /// Window rectangle of `hwnd` in screen coordinates.
    pub fn screen_rect(&self, hwnd: u32) -> Rect {
        let Some(w) = self.windows.get(&hwnd) else { return Rect::default() };
        if hwnd == self.desktop {
            return w.rect;
        }
        let (px, py) = self.client_origin(w.parent);
        w.rect.offset(px, py)
    }

    /// Client rectangle of `hwnd` in screen coordinates.
    pub fn screen_client(&self, hwnd: u32) -> Rect {
        let Some(w) = self.windows.get(&hwnd) else { return Rect::default() };
        if hwnd == self.desktop {
            return w.client;
        }
        let (px, py) = self.client_origin(w.parent);
        w.client.offset(px, py)
    }

    /// The top-level ancestor of `hwnd` (itself for a top-level window).
    pub fn top_level(&self, hwnd: u32) -> u32 {
        let mut h = hwnd;
        while let Some(w) = self.windows.get(&h) {
            if w.parent == self.desktop || w.parent == 0 || !w.is_child() {
                return h;
            }
            h = w.parent;
        }
        h
    }

    /// `hwnd` and every descendant, parents before children.
    pub fn subtree(&self, hwnd: u32) -> Vec<u32> {
        let mut out = vec![hwnd];
        let mut i = 0;
        while i < out.len() {
            if let Some(w) = self.windows.get(&out[i]) {
                out.extend(w.children.iter().copied());
            }
            i += 1;
        }
        out
    }

    /// Whether `hwnd` is visible together with all its ancestors.
    pub fn really_visible(&self, hwnd: u32) -> bool {
        let mut h = hwnd;
        while let Some(w) = self.windows.get(&h) {
            if h == self.desktop {
                return true;
            }
            if !w.visible() {
                return false;
            }
            h = w.parent;
        }
        false
    }

    /// Whether `ancestor` is `hwnd` or one of its ancestors.
    pub fn is_self_or_ancestor(&self, ancestor: u32, hwnd: u32) -> bool {
        let mut h = hwnd;
        while h != 0 {
            if h == ancestor {
                return true;
            }
            h = self.windows.get(&h).map_or(0, |w| w.parent);
        }
        false
    }

    pub fn class_by_atom(&self, atom: u16) -> Option<&Class> {
        self.classes.iter().find(|c| c.atom == atom)
    }
}

/// The calling thread's USER state lock.
pub fn user<'a>(ctx: &Ctx<'a>) -> MutexGuard<'a, UserState> {
    ctx.process.ui.user.lock().unwrap()
}

/// Wakes every thread waiting for messages.
pub fn wake(ctx: &Ctx) {
    ctx.process.ui.wake.notify_all();
}

/// Milliseconds since process start, the `MSG.time` clock.
pub fn msg_time(ctx: &Ctx) -> u32 {
    super::kernel32::tick_count(ctx.process.start)
}

/// `MAKELONG`.
pub fn make_long(lo: i32, hi: i32) -> u32 {
    (lo as u32 & 0xFFFF) | ((hi as u32 & 0xFFFF) << 16)
}

pub fn loword(v: u32) -> u32 {
    v & 0xFFFF
}

pub fn hiword(v: u32) -> u32 {
    v >> 16
}

/// Signed 16-bit coordinates packed in an `LPARAM`.
pub fn point_from_lparam(v: u32) -> (i32, i32) {
    (i32::from(v as u16 as i16), i32::from((v >> 16) as u16 as i16))
}
