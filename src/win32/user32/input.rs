//! Keyboard and mouse: activation, focus and capture, key state, the
//! cursor, and turning host events into input messages.
//!
//! Mouse-look: when the active application has hidden the cursor
//! (`ShowCursor` count below zero) and confined it (`ClipCursor` or
//! `SetCapture`), the real cursor is detached from the mouse and the
//! guest sees a virtual cursor that moves by the raw mouse motion and is
//! clamped to the clip rectangle. `SetCursorPos` moves that virtual
//! cursor, so the usual "re-centre every frame" pattern yields smooth,
//! unbounded deltas without warping the real cursor. DirectInput devices
//! receive the raw motion directly.

use std::time::{Duration, Instant};

use super::super::abi::{Ctx, stdcall};
use super::super::table::HostTable;
use super::message::send;
use super::window::{nc_insets, set_window_pos};
use super::*;
use crate::host::{self, HostEvent, keymap};
use crate::mem::Fault;

pub fn register(t: &mut HostTable) {
    let u = "user32";
    t.add(u, "SetFocus", stdcall!(set_focus_import));
    t.add(u, "GetFocus", stdcall!(get_focus));
    t.add(u, "SetActiveWindow", stdcall!(set_active_window));
    t.add(u, "GetActiveWindow", stdcall!(get_active_window));
    t.add(u, "GetForegroundWindow", stdcall!(get_foreground_window));
    t.add(u, "SetForegroundWindow", stdcall!(set_foreground_window));
    t.add(u, "AttachThreadInput", stdcall!(attach_thread_input));
    t.add(u, "SetCapture", stdcall!(set_capture));
    t.add(u, "ReleaseCapture", stdcall!(release_capture));
    t.add(u, "GetCapture", stdcall!(get_capture));
    t.add(u, "GetKeyState", stdcall!(get_key_state));
    t.add(u, "GetAsyncKeyState", stdcall!(get_async_key_state));
    t.add(u, "GetKeyboardState", stdcall!(get_keyboard_state));
    t.add(u, "SetKeyboardState", stdcall!(set_keyboard_state));
    t.add(u, "MapVirtualKeyA", stdcall!(map_virtual_key));
    t.add(u, "MapVirtualKeyW", stdcall!(map_virtual_key));
    t.add(u, "ToAscii", stdcall!(to_ascii));
    t.add(u, "GetCursorPos", stdcall!(get_cursor_pos));
    t.add(u, "SetCursorPos", stdcall!(set_cursor_pos));
    t.add(u, "ClipCursor", stdcall!(clip_cursor));
    t.add(u, "GetClipCursor", stdcall!(get_clip_cursor));
    t.add(u, "ShowCursor", stdcall!(show_cursor));
    t.add(u, "SetCursor", stdcall!(set_cursor));
    t.add(u, "GetCursor", stdcall!(get_cursor));
    t.add(u, "RegisterHotKey", stdcall!(register_hot_key));
    t.add(u, "UnregisterHotKey", stdcall!(unregister_hot_key));
    t.add(u, "GetDoubleClickTime", stdcall!(get_double_click_time));
}

/// Thread owning a window (0 when it does not exist).
fn thread_of(ctx: &Ctx, hwnd: u32) -> u32 {
    user(ctx).window(hwnd).map_or(0, |w| w.thread)
}

/// Top-level windows of `thread`.
fn thread_top_levels(ctx: &Ctx, thread: u32) -> Vec<u32> {
    let u = user(ctx);
    u.window(u.desktop)
        .map(|d| d.children.iter().copied().filter(|&h| u.window(h).is_some_and(|w| w.thread == thread)).collect())
        .unwrap_or_default()
}

/// Makes `hwnd` (a top-level window, or 0) the active window with the
/// messages Windows sends; returns the previously active window.
/// `from_host` is set when the host already made the window key.
pub fn set_active(ctx: &mut Ctx, hwnd: u32, from_host: bool) -> u32 {
    let (old, old_thread, new_thread, active_thread) = {
        let u = user(ctx);
        let old = u.input.active;
        (old, u.window(old).map_or(0, |w| w.thread), u.window(hwnd).map_or(0, |w| w.thread), u.active_thread)
    };
    if old == hwnd {
        if hwnd != 0 && !from_host {
            host::activate_window(hwnd);
        }
        return old;
    }
    if hwnd != 0 && new_thread == 0 {
        return 0;
    }
    if old != 0 {
        let minimized = user(ctx).window(old).is_some_and(|w| w.style & WS_MINIMIZE != 0);
        send(ctx, old, WM_NCACTIVATE, 0, hwnd);
        send(ctx, old, WM_ACTIVATE, make_long(WA_INACTIVE as i32, i32::from(minimized)), hwnd);
    }
    user(ctx).input.active = hwnd;
    if new_thread != active_thread {
        if active_thread != 0 && old_thread != 0 {
            for h in thread_top_levels(ctx, old_thread) {
                send(ctx, h, WM_ACTIVATEAPP, 0, new_thread);
            }
        }
        if new_thread != 0 {
            for h in thread_top_levels(ctx, new_thread) {
                send(ctx, h, WM_ACTIVATEAPP, 1, old_thread);
            }
        }
        user(ctx).active_thread = new_thread;
    }
    if hwnd != 0 && super::window::window_exists(ctx, hwnd) {
        let minimized = user(ctx).window(hwnd).is_some_and(|w| w.style & WS_MINIMIZE != 0);
        send(ctx, hwnd, WM_NCACTIVATE, 1, old);
        send(ctx, hwnd, WM_ACTIVATE, make_long(WA_ACTIVE as i32, i32::from(minimized)), old);
        if !from_host {
            host::activate_window(hwnd);
        }
    } else {
        set_focus(ctx, 0);
    }
    update_mouse_mode(&mut user(ctx));
    old
}

/// Activates another top-level window of the same thread than `hwnd`
/// (its owner first), or none.
pub fn activate_other(ctx: &mut Ctx, hwnd: u32) {
    let next = {
        let u = user(ctx);
        let Some(w) = u.window(hwnd) else { return };
        let owner = w.owner;
        let thread = w.thread;
        if owner != 0 && u.really_visible(owner) {
            owner
        } else {
            u.window(u.desktop)
                .and_then(|d| {
                    d.children.iter().copied().find(|&h| {
                        h != hwnd && u.window(h).is_some_and(|o| o.thread == thread && o.style & WS_MINIMIZE == 0) && u.really_visible(h)
                    })
                })
                .unwrap_or(0)
        }
    };
    set_active(ctx, next, false);
}

/// Gives the keyboard focus to `hwnd` (activating its top-level window
/// first); returns the previous focus window.
pub fn set_focus(ctx: &mut Ctx, hwnd: u32) -> u32 {
    if hwnd != 0 {
        let top = {
            let u = user(ctx);
            if u.window(hwnd).is_none() {
                drop(u);
                return ctx.fail(ERROR_INVALID_WINDOW_HANDLE, 0);
            }
            u.top_level(hwnd)
        };
        if user(ctx).input.active != top {
            set_active(ctx, top, false);
        }
    }
    let old = {
        let mut u = user(ctx);
        let old = u.input.focus;
        if old == hwnd {
            return old;
        }
        u.input.focus = hwnd;
        old
    };
    if old != 0 && super::window::window_exists(ctx, old) {
        send(ctx, old, WM_KILLFOCUS, hwnd, 0);
    }
    if hwnd != 0 && user(ctx).input.focus == hwnd {
        send(ctx, hwnd, WM_SETFOCUS, old, 0);
    }
    old
}

fn set_focus_import(ctx: &mut Ctx, hwnd: u32) -> u32 {
    set_focus(ctx, hwnd)
}

fn get_focus(ctx: &mut Ctx) -> u32 {
    user(ctx).input.focus
}

fn set_active_window(ctx: &mut Ctx, hwnd: u32) -> u32 {
    let top = if hwnd == 0 { 0 } else { user(ctx).top_level(hwnd) };
    set_active(ctx, top, false)
}

fn get_active_window(ctx: &mut Ctx) -> u32 {
    user(ctx).input.active
}

fn get_foreground_window(ctx: &mut Ctx) -> u32 {
    user(ctx).input.active
}

fn set_foreground_window(ctx: &mut Ctx, hwnd: u32) -> bool {
    if !super::window::window_exists(ctx, hwnd) {
        return false;
    }
    let top = user(ctx).top_level(hwnd);
    set_active(ctx, top, false);
    true
}

fn attach_thread_input(_ctx: &mut Ctx, _from: u32, _to: u32, _attach: bool) -> bool {
    true
}

fn set_capture(ctx: &mut Ctx, hwnd: u32) -> u32 {
    let old = {
        let mut u = user(ctx);
        let old = u.input.capture;
        u.input.capture = if u.window(hwnd).is_some() { hwnd } else { 0 };
        update_mouse_mode(&mut u);
        old
    };
    if old != 0 && old != hwnd {
        send(ctx, old, WM_CAPTURECHANGED, 0, hwnd);
    }
    old
}

fn release_capture(ctx: &mut Ctx) -> bool {
    let old = {
        let mut u = user(ctx);
        let old = std::mem::take(&mut u.input.capture);
        update_mouse_mode(&mut u);
        old
    };
    if old != 0 {
        send(ctx, old, WM_CAPTURECHANGED, 0, 0);
    }
    true
}

fn get_capture(ctx: &mut Ctx) -> u32 {
    user(ctx).input.capture
}

/// Asks the host for mouse-look and cursor visibility matching the guest
/// state.
pub fn update_mouse_mode(u: &mut UserState) {
    let i = &u.input;
    let hidden = i.show_count < 0 || i.cursor_handle == 0;
    let ours = i.active != 0 && (i.host_focus || !host::is_active());
    let captured = ours && hidden && (i.clip.is_some() || i.capture != 0);
    let hide = ours && hidden;
    if captured != u.input.host_captured {
        u.input.host_captured = captured;
        host::set_mouse_captured(captured);
    }
    if hide != u.input.cursor_hidden {
        u.input.cursor_hidden = hide;
        host::set_cursor_visible(!hide);
    }
}

/// Sign-extended `SHORT` key state value.
fn short(v: u16) -> u32 {
    i32::from(v as i16) as u32
}

fn get_key_state(ctx: &mut Ctx, vk: u32) -> u32 {
    let me = ctx.thread_id();
    let mut u = user(ctx);
    let s = u.queue(me).key_state[(vk & 0xFF) as usize];
    let down = if s & 0x80 != 0 { 0xFF80u16 } else { 0 };
    short(down | u16::from(s & 1))
}

fn get_async_key_state(ctx: &mut Ctx, vk: u32) -> u32 {
    pump_host(ctx);
    let mut u = user(ctx);
    let s = &mut u.input.async_keys[(vk & 0xFF) as usize];
    let value = if *s & 0x80 != 0 { 0x8000u16 } else { 0 } | u16::from(*s & 1);
    *s &= !1;
    short(value)
}

fn get_keyboard_state(ctx: &mut Ctx, out: u32) -> Result<bool, Fault> {
    let me = ctx.thread_id();
    let state = user(ctx).queue(me).key_state;
    ctx.mem().write_bytes(out, &state)?;
    Ok(true)
}

fn set_keyboard_state(ctx: &mut Ctx, state: u32) -> Result<bool, Fault> {
    let bytes = ctx.mem().read_bytes(state, 256)?;
    let me = ctx.thread_id();
    let mut u = user(ctx);
    u.queue(me).key_state.copy_from_slice(&bytes);
    for vk in [keymap::VK_CAPITAL, keymap::VK_NUMLOCK, keymap::VK_SCROLL] {
        u.input.toggles[usize::from(vk)] = bytes[usize::from(vk)] & 1 != 0;
    }
    Ok(true)
}

fn map_virtual_key(_ctx: &mut Ctx, code: u32, kind: u32) -> u32 {
    match kind {
        0 => keymap::vk_to_scan(code as u8).map_or(0, |k| u32::from(k.scan)),
        1 => keymap::scan_to_vk(code as u8, false).map_or(0, |k| u32::from(k.vk)),
        2 => match keymap::us_char(code as u8, false, true, false) {
            Some(c) if c.is_ascii_alphabetic() => u32::from(c.to_ascii_uppercase()),
            Some(c) => u32::from(c),
            None => 0,
        },
        3 => keymap::scan_to_vk(code as u8, code & 0xE000 == 0xE000).map_or(0, |k| u32::from(k.side_vk)),
        _ => 0,
    }
}

fn to_ascii(ctx: &mut Ctx, vk: u32, _scan: u32, state: u32, out: u32, _flags: u32) -> Result<i32, Fault> {
    let s = if state != 0 { ctx.mem().read_bytes(state, 256)? } else { vec![0; 256] };
    let down = |k: u8| s[usize::from(k)] & 0x80 != 0;
    let c = keymap::us_char(
        vk as u8,
        down(keymap::VK_SHIFT),
        s[usize::from(keymap::VK_CAPITAL)] & 1 != 0,
        down(keymap::VK_CONTROL) && !down(keymap::VK_MENU),
    );
    match c {
        Some(c) => {
            ctx.mem().write_u16(out, u16::from(c))?;
            Ok(1)
        }
        None => Ok(0),
    }
}

/// Clamps a guest screen point to the clip rectangle (or the screen).
fn clamp_cursor(u: &UserState, x: f64, y: f64) -> (f64, f64) {
    let screen = Rect::new(0, 0, u.mode.width as i32, u.mode.height as i32);
    let r = u.input.clip.unwrap_or(screen);
    let x = x.clamp(f64::from(r.left), f64::from(r.right.max(r.left + 1) - 1));
    let y = y.clamp(f64::from(r.top), f64::from(r.bottom.max(r.top + 1) - 1));
    (x, y)
}

fn get_cursor_pos(ctx: &mut Ctx, point: u32) -> Result<bool, Fault> {
    pump_host(ctx);
    let (x, y) = {
        let mut u = user(ctx);
        if !u.input.host_captured
            && let Some((x, y)) = host::cursor_position()
        {
            u.input.cursor = (x, y);
        }
        u.input.cursor
    };
    ctx.mem().write_u32(point, x.floor() as i32 as u32)?;
    ctx.mem().write_u32(point + 4, y.floor() as i32 as u32)?;
    Ok(true)
}

fn set_cursor_pos(ctx: &mut Ctx, x: i32, y: i32) -> bool {
    let mut u = user(ctx);
    let (cx, cy) = clamp_cursor(&u, f64::from(x), f64::from(y));
    u.input.cursor = (cx, cy);
    if !u.input.host_captured {
        host::warp_cursor(cx as i32, cy as i32);
    }
    true
}

fn clip_cursor(ctx: &mut Ctx, rect: u32) -> Result<bool, Fault> {
    let clip = if rect == 0 { None } else { Some(Rect::read(ctx.mem(), rect)?) };
    let mut u = user(ctx);
    u.input.clip = clip.map(|r| {
        let screen = Rect::new(0, 0, u.mode.width as i32, u.mode.height as i32);
        let c = r.intersect(&screen);
        if c.is_empty() { screen } else { c }
    });
    let (x, y) = clamp_cursor(&u, u.input.cursor.0, u.input.cursor.1);
    u.input.cursor = (x, y);
    update_mouse_mode(&mut u);
    Ok(true)
}

fn get_clip_cursor(ctx: &mut Ctx, rect: u32) -> Result<bool, Fault> {
    let r = {
        let u = user(ctx);
        u.input.clip.unwrap_or(Rect::new(0, 0, u.mode.width as i32, u.mode.height as i32))
    };
    r.write(ctx.mem(), rect)?;
    Ok(true)
}

fn show_cursor(ctx: &mut Ctx, show: bool) -> i32 {
    let mut u = user(ctx);
    u.input.show_count += if show { 1 } else { -1 };
    update_mouse_mode(&mut u);
    u.input.show_count
}

fn set_cursor(ctx: &mut Ctx, cursor: u32) -> u32 {
    let mut u = user(ctx);
    let old = std::mem::replace(&mut u.input.cursor_handle, cursor);
    update_mouse_mode(&mut u);
    old
}

fn get_cursor(ctx: &mut Ctx) -> u32 {
    user(ctx).input.cursor_handle
}

fn register_hot_key(ctx: &mut Ctx, hwnd: u32, id: u32, modifiers: u32, vk: u32) -> bool {
    let me = ctx.thread_id();
    let mut u = user(ctx);
    if u.hotkeys.iter().any(|&(_, _, m, v)| m == modifiers & 0xF && v == vk) {
        drop(u);
        return ctx.fail(ERROR_HOTKEY_ALREADY_REGISTERED, false);
    }
    let owner = if hwnd == 0 { me | 0x8000_0000 } else { hwnd };
    u.hotkeys.push((owner, id, modifiers & 0xF, vk));
    true
}

fn unregister_hot_key(ctx: &mut Ctx, hwnd: u32, id: u32) -> bool {
    let me = ctx.thread_id();
    let owner = if hwnd == 0 { me | 0x8000_0000 } else { hwnd };
    let mut u = user(ctx);
    let before = u.hotkeys.len();
    u.hotkeys.retain(|&(h, i, _, _)| !(h == owner && i == id));
    u.hotkeys.len() != before
}

fn get_double_click_time(_ctx: &mut Ctx) -> u32 {
    500
}

/// `MK_*` flags of the current async state.
fn mouse_key_flags(u: &UserState) -> u32 {
    let down = |vk: u8| u.input.async_keys[usize::from(vk)] & 0x80 != 0;
    let mut f = 0;
    for (vk, flag) in [
        (keymap::VK_LBUTTON, MK_LBUTTON),
        (keymap::VK_RBUTTON, MK_RBUTTON),
        (keymap::VK_SHIFT, MK_SHIFT),
        (keymap::VK_CONTROL, MK_CONTROL),
        (keymap::VK_MBUTTON, MK_MBUTTON),
        (keymap::VK_XBUTTON1, MK_XBUTTON1),
        (keymap::VK_XBUTTON2, MK_XBUTTON2),
    ] {
        if down(vk) {
            f |= flag;
        }
    }
    f
}

fn set_async(u: &mut UserState, vk: u8, down: bool) {
    let s = &mut u.input.async_keys[usize::from(vk)];
    if down {
        *s |= 0x81;
    } else {
        *s &= !0x80;
    }
}

/// Appends a posted input message to the queue of the thread owning
/// `hwnd`; consecutive mouse moves to one window are merged.
fn post_input(u: &mut UserState, hwnd: u32, message: u32, wparam: u32, lparam: u32, time: u32) {
    let Some(thread) = u.window(hwnd).map(|w| w.thread) else { return };
    let pt = (u.input.cursor.0.floor() as i32, u.input.cursor.1.floor() as i32);
    let q = u.queue(thread);
    if message == WM_MOUSEMOVE
        && let Some(last) = q.posted.back_mut()
        && last.message == WM_MOUSEMOVE
        && last.hwnd == hwnd
    {
        *last = Msg { hwnd, message, wparam, lparam, time, pt };
        return;
    }
    q.posted.push_back(Msg { hwnd, message, wparam, lparam, time, pt });
}

/// Window receiving mouse input at the current cursor position.
fn mouse_target(u: &UserState) -> u32 {
    if u.input.capture != 0 {
        return u.input.capture;
    }
    let (x, y) = (u.input.cursor.0.floor() as i32, u.input.cursor.1.floor() as i32);
    super::window::window_at(u, x, y)
}

/// Client coordinates of the cursor in `hwnd`, packed in an `LPARAM`.
fn client_lparam(u: &UserState, hwnd: u32) -> u32 {
    let (ox, oy) = u.client_origin(hwnd);
    make_long(u.input.cursor.0.floor() as i32 - ox, u.input.cursor.1.floor() as i32 - oy)
}

fn key_event(u: &mut UserState, hwnd: u32, key: keymap::Key, down: bool, repeat: bool, text: &str, time: u32) {
    let vk = key.vk;
    let was_down = u.input.async_keys[usize::from(vk)] & 0x80 != 0;
    set_async(u, vk, down);
    set_async(u, key.side_vk, down);
    if down && !repeat && matches!(vk, keymap::VK_CAPITAL | keymap::VK_NUMLOCK | keymap::VK_SCROLL) {
        let t = &mut u.input.toggles[usize::from(vk)];
        *t = !*t;
        let on = *t;
        let s = &mut u.input.async_keys[usize::from(vk)];
        *s = (*s & !1) | u8::from(on);
    }
    let async_down = |u: &UserState, k: u8| u.input.async_keys[usize::from(k)] & 0x80 != 0;
    let alt = async_down(u, keymap::VK_MENU);
    let ctrl = async_down(u, keymap::VK_CONTROL);
    if down && !repeat {
        let mods = u32::from(alt) | (u32::from(ctrl) << 1) | (u32::from(async_down(u, keymap::VK_SHIFT)) << 2);
        let hotkey = u.hotkeys.iter().find(|&&(_, _, m, v)| v == u32::from(vk) && m == mods).copied();
        if let Some((owner, id, m, v)) = hotkey {
            if owner & 0x8000_0000 == 0 {
                post_input(u, owner, WM_HOTKEY, id, m | (v << 16), time);
            }
            return;
        }
    }
    let target = if u.input.focus != 0 { u.input.focus } else { u.input.active };
    let _ = hwnd;
    if target == 0 {
        return;
    }
    let sys = (alt && !ctrl) || vk == keymap::VK_F10 || (u.input.focus == 0);
    let message = match (down, sys) {
        (true, false) => WM_KEYDOWN,
        (true, true) => WM_SYSKEYDOWN,
        (false, false) => WM_KEYUP,
        (false, true) => WM_SYSKEYUP,
    };
    let previous = if down { u32::from(repeat || was_down) } else { 1 };
    let lparam = 1
        | (u32::from(key.scan) << 16)
        | (u32::from(key.extended) << 24)
        | (u32::from(alt) << 29)
        | (previous << 30)
        | (u32::from(!down) << 31);
    if down && !text.is_empty()
        && let Some(thread) = u.window(target).map(|w| w.thread)
    {
        let q = u.queue(thread);
        q.key_text.push_back((lparam, u32::from(vk), text.to_string()));
        while q.key_text.len() > 32 {
            q.key_text.pop_front();
        }
    }
    post_input(u, target, message, u32::from(vk), lparam, time);
}

fn button_messages(button: u8) -> (u32, u32, u32, u8, u32) {
    match button {
        0 => (WM_LBUTTONDOWN, WM_LBUTTONUP, WM_LBUTTONDBLCLK, keymap::VK_LBUTTON, 0),
        1 => (WM_RBUTTONDOWN, WM_RBUTTONUP, WM_RBUTTONDBLCLK, keymap::VK_RBUTTON, 0),
        2 => (WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MBUTTONDBLCLK, keymap::VK_MBUTTON, 0),
        3 => (WM_XBUTTONDOWN, WM_XBUTTONUP, WM_XBUTTONDBLCLK, keymap::VK_XBUTTON1, 1),
        _ => (WM_XBUTTONDOWN, WM_XBUTTONUP, WM_XBUTTONDBLCLK, keymap::VK_XBUTTON2, 2),
    }
}

/// Feeds host events into input state, DirectInput and the message
/// queues; window notifications go to the owning thread's queue.
pub fn pump_events(ctx: &Ctx, events: Vec<HostEvent>) {
    if events.is_empty() {
        return;
    }
    let time = msg_time(ctx);
    let scale = host::display::screen_map().scale.max(0.01);
    {
        let mut u = user(ctx);
        for event in &events {
            let route = |u: &mut UserState, hwnd: u32, action: HostAction| {
                if let Some(thread) = u.window(hwnd).map(|w| w.thread) {
                    u.queue(thread).host.push_back(action);
                }
            };
            match event {
                HostEvent::Key { hwnd, key, down, repeat, text } => {
                    key_event(&mut u, *hwnd, *key, *down, *repeat, text, time);
                    ctx.process.ui.dinput.lock().unwrap().key(key.dik(), *down, time);
                }
                HostEvent::MouseMove { hwnd, x, y, dx, dy } => {
                    if u.input.host_captured {
                        let (cx, cy) = (u.input.cursor.0 + dx / scale, u.input.cursor.1 + dy / scale);
                        u.input.cursor = clamp_cursor(&u, cx, cy);
                    } else {
                        let (ox, oy) = u.client_origin(*hwnd);
                        u.input.cursor = (f64::from(ox) + x, f64::from(oy) + y);
                    }
                    ctx.process.ui.dinput.lock().unwrap().mouse_motion(*dx, *dy, time);
                    let target = mouse_target(&u);
                    if target != 0 {
                        let flags = mouse_key_flags(&u);
                        let lparam = client_lparam(&u, target);
                        post_input(&mut u, target, WM_MOUSEMOVE, flags, lparam, time);
                    }
                }
                HostEvent::MouseButton { hwnd, button, down, x, y } => {
                    if !u.input.host_captured {
                        let (ox, oy) = u.client_origin(*hwnd);
                        u.input.cursor = (f64::from(ox) + x, f64::from(oy) + y);
                    }
                    let (down_msg, up_msg, dbl_msg, vk, xbutton) = button_messages(*button);
                    set_async(&mut u, vk, *down);
                    ctx.process.ui.dinput.lock().unwrap().mouse_button(*button, *down, time);
                    let target = mouse_target(&u);
                    if target == 0 {
                        continue;
                    }
                    let pos = (u.input.cursor.0.floor() as i32, u.input.cursor.1.floor() as i32);
                    let mut message = if *down { down_msg } else { up_msg };
                    if *down {
                        let dbl_class = u
                            .window(target)
                            .and_then(|w| u.class_by_atom(w.class_atom))
                            .is_some_and(|c| c.style & CS_DBLCLKS != 0);
                        let now = Instant::now();
                        let is_double = u.input.last_click.is_some_and(|(b, t, p, h)| {
                            b == *button
                                && h == target
                                && now.duration_since(t) < Duration::from_millis(500)
                                && (p.0 - pos.0).abs() <= 2
                                && (p.1 - pos.1).abs() <= 2
                        });
                        if is_double && dbl_class {
                            message = dbl_msg;
                            u.input.last_click = None;
                        } else {
                            u.input.last_click = Some((*button, now, pos, target));
                        }
                    }
                    let flags = mouse_key_flags(&u) | (xbutton << 16);
                    let lparam = client_lparam(&u, target);
                    post_input(&mut u, target, message, flags, lparam, time);
                }
                HostEvent::Wheel { delta, .. } => {
                    ctx.process.ui.dinput.lock().unwrap().mouse_wheel(*delta, time);
                    let target = if u.input.focus != 0 { u.input.focus } else { u.input.active };
                    if target != 0 {
                        let flags = mouse_key_flags(&u) | ((*delta as u32) << 16);
                        let lparam = make_long(u.input.cursor.0 as i32, u.input.cursor.1 as i32);
                        post_input(&mut u, target, WM_MOUSEWHEEL, flags, lparam, time);
                    }
                }
                HostEvent::Resized { hwnd, width, height } => {
                    route(&mut u, *hwnd, HostAction::Resized { hwnd: *hwnd, width: *width, height: *height })
                }
                HostEvent::Moved { hwnd, x, y } => route(&mut u, *hwnd, HostAction::Moved { hwnd: *hwnd, x: *x, y: *y }),
                HostEvent::Focus { hwnd, active } => {
                    // A window the guest already deactivated (activating
                    // another of its windows) reports its loss late; the
                    // application keeps the focus.
                    let top = u.top_level(*hwnd);
                    let stale = !*active && u.input.active != 0 && u.input.active != top;
                    if stale {
                        route(&mut u, *hwnd, HostAction::Focus { hwnd: *hwnd, active: false });
                        continue;
                    }
                    u.input.host_focus = *active;
                    if !*active {
                        // Keys held while focus leaves never report their release.
                        for s in u.input.async_keys.iter_mut() {
                            *s &= !0x80;
                        }
                        ctx.process.ui.dinput.lock().unwrap().focus_lost();
                    }
                    update_mouse_mode(&mut u);
                    route(&mut u, *hwnd, HostAction::Focus { hwnd: *hwnd, active: *active })
                }
                HostEvent::Close { hwnd } => route(&mut u, *hwnd, HostAction::Close { hwnd: *hwnd }),
                HostEvent::Restore { hwnd } => route(&mut u, *hwnd, HostAction::Restore { hwnd: *hwnd }),
            }
        }
    }
    ctx.process.ui.wake.notify_all();
}

/// Drains the host event queue (see [`pump_events`]).
pub fn pump_host(ctx: &Ctx) {
    if host::is_active() {
        pump_events(ctx, host::drain_events());
    }
}

/// Applies a host window notification on the thread owning the window.
pub fn apply_host_action(ctx: &mut Ctx, action: HostAction) {
    match action {
        HostAction::Resized { hwnd, width, height } => {
            let info = user(ctx).window(hwnd).map(|w| (w.style, w.ex_style, w.menu != 0, w.rect));
            if let Some((style, ex_style, menu, rect)) = info {
                let i = nc_insets(style, ex_style, menu);
                let (w, h) = (width as i32 + i.left + i.right, height as i32 + i.top + i.bottom);
                set_window_pos(ctx, hwnd, 0, rect.left, rect.top, w, h, SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOMOVE);
            }
        }
        HostAction::Moved { hwnd, x, y } => {
            let info = user(ctx).window(hwnd).map(|w| (w.rect, w.client));
            if let Some((rect, client)) = info {
                let (nx, ny) = (x - (client.left - rect.left), y - (client.top - rect.top));
                set_window_pos(ctx, hwnd, 0, nx, ny, 0, 0, SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOSIZE);
            }
        }
        HostAction::Focus { hwnd, active } => {
            if active {
                let top = user(ctx).top_level(hwnd);
                set_active(ctx, top, true);
            } else {
                // Only the active window losing the host's focus deactivates
                // the application: a window the guest already deactivated
                // (activating another) reports its loss late.
                let (active, top) = {
                    let u = user(ctx);
                    (u.input.active, u.top_level(hwnd))
                };
                if active != 0 && active == top {
                    set_active(ctx, 0, true);
                }
            }
        }
        HostAction::Close { hwnd } => {
            send(ctx, hwnd, WM_SYSCOMMAND, SC_CLOSE, 0);
        }
        HostAction::Restore { hwnd } => {
            // What the taskbar does for a click on a minimised window's
            // button: the window restores itself (DefWindowProc shows it
            // with SW_RESTORE, which activates it).
            let minimized = user(ctx).window(hwnd).is_some_and(|w| w.style & WS_MINIMIZE != 0);
            if minimized {
                send(ctx, hwnd, WM_SYSCOMMAND, SC_RESTORE, 0);
            } else {
                set_active(ctx, hwnd, false);
            }
        }
    }
}
