//! The window tree: creation and destruction with the messages Windows
//! sends, positions and sizes, visibility, window longs, text, properties
//! and enumeration.

use super::super::abi::{Ctx, stdcall};
use super::super::guest_call::CallConv;
use super::super::kernel32::{Enc, put_u32, write_u32s};
use super::super::table::HostTable;
use super::class::{ClassName, ensure_system_classes, find_class};
use super::message::send;
use super::*;
use crate::host;
use crate::mem::Fault;

pub fn register(t: &mut HostTable) {
    let u = "user32";
    t.add(u, "CreateWindowExA", stdcall!(create_window_ex_a));
    t.add(u, "CreateWindowExW", stdcall!(create_window_ex_w));
    t.add(u, "DestroyWindow", stdcall!(destroy_window_import));
    t.add(u, "ShowWindow", stdcall!(show_window_import));
    t.add(u, "MoveWindow", stdcall!(move_window));
    t.add(u, "SetWindowPos", stdcall!(set_window_pos_import));
    t.add(u, "BeginDeferWindowPos", stdcall!(begin_defer_window_pos));
    t.add(u, "DeferWindowPos", stdcall!(defer_window_pos));
    t.add(u, "EndDeferWindowPos", stdcall!(end_defer_window_pos));
    t.add(u, "BringWindowToTop", stdcall!(bring_window_to_top));
    t.add(u, "GetWindowRect", stdcall!(get_window_rect));
    t.add(u, "GetClientRect", stdcall!(get_client_rect));
    t.add(u, "ClientToScreen", stdcall!(client_to_screen));
    t.add(u, "ScreenToClient", stdcall!(screen_to_client));
    t.add(u, "MapWindowPoints", stdcall!(map_window_points));
    t.add(u, "AdjustWindowRect", stdcall!(adjust_window_rect));
    t.add(u, "AdjustWindowRectEx", stdcall!(adjust_window_rect_ex));
    t.add(u, "GetWindowLongA", stdcall!(get_window_long));
    t.add(u, "GetWindowLongW", stdcall!(get_window_long));
    t.add(u, "SetWindowLongA", stdcall!(set_window_long_a));
    t.add(u, "SetWindowLongW", stdcall!(set_window_long_w));
    t.add(u, "GetParent", stdcall!(get_parent));
    t.add(u, "SetParent", stdcall!(set_parent));
    t.add(u, "GetAncestor", stdcall!(get_ancestor));
    t.add(u, "GetWindow", stdcall!(get_window));
    t.add(u, "GetTopWindow", stdcall!(get_top_window));
    t.add(u, "GetDesktopWindow", stdcall!(get_desktop_window));
    t.add(u, "IsWindow", stdcall!(is_window));
    t.add(u, "IsChild", stdcall!(is_child));
    t.add(u, "IsWindowVisible", stdcall!(is_window_visible));
    t.add(u, "IsWindowEnabled", stdcall!(is_window_enabled));
    t.add(u, "EnableWindow", stdcall!(enable_window));
    t.add(u, "IsIconic", stdcall!(is_iconic));
    t.add(u, "IsZoomed", stdcall!(is_zoomed));
    t.add(u, "GetWindowTextA", stdcall!(get_window_text_a));
    t.add(u, "GetWindowTextW", stdcall!(get_window_text_w));
    t.add(u, "GetWindowTextLengthA", stdcall!(get_window_text_length));
    t.add(u, "GetWindowTextLengthW", stdcall!(get_window_text_length));
    t.add(u, "SetWindowTextA", stdcall!(set_window_text_a));
    t.add(u, "SetWindowTextW", stdcall!(set_window_text_w));
    t.add(u, "GetPropA", stdcall!(get_prop_a));
    t.add(u, "SetPropA", stdcall!(set_prop_a));
    t.add(u, "RemovePropA", stdcall!(remove_prop_a));
    t.add(u, "EnumChildWindows", stdcall!(enum_child_windows));
    t.add(u, "EnumWindows", stdcall!(enum_windows));
    t.add(u, "EnumThreadWindows", stdcall!(enum_thread_windows));
    t.add(u, "FindWindowA", stdcall!(find_window_a));
    t.add(u, "FindWindowExA", stdcall!(find_window_ex_a));
    t.add(u, "GetWindowThreadProcessId", stdcall!(get_window_thread_process_id));
    t.add(u, "WindowFromPoint", stdcall!(window_from_point));
    t.add(u, "ChildWindowFromPoint", stdcall!(child_window_from_point));
}

const ERROR_TLW_WITH_WSCHILD: u32 = 1406;
const ERROR_ACCESS_DENIED: u32 = 5;

/// Non-client border widths around the client area, as
/// `AdjustWindowRectEx` adds them (classic metrics).
pub fn nc_insets(style: u32, ex_style: u32, menu: bool) -> Rect {
    let mut adjust = 0;
    if ex_style & (WS_EX_STATICEDGE | WS_EX_DLGMODALFRAME) == WS_EX_STATICEDGE {
        adjust = 1;
    } else if ex_style & WS_EX_DLGMODALFRAME != 0 || style & (WS_THICKFRAME | WS_DLGFRAME) != 0 {
        adjust = 2;
    }
    if style & WS_THICKFRAME != 0 {
        adjust += 1;
    }
    if style & (WS_BORDER | WS_DLGFRAME) != 0 || ex_style & WS_EX_DLGMODALFRAME != 0 {
        adjust += 1;
    }
    let mut r = Rect::new(adjust, adjust, adjust, adjust);
    if style & WS_CAPTION == WS_CAPTION {
        r.top += if ex_style & WS_EX_TOOLWINDOW != 0 { misc::SM_CYSMCAPTION_VALUE } else { misc::SM_CYCAPTION_VALUE };
    }
    if menu {
        r.top += misc::SM_CYMENU_VALUE;
    }
    if ex_style & WS_EX_CLIENTEDGE != 0 {
        r = Rect::new(r.left + 2, r.top + 2, r.right + 2, r.bottom + 2);
    }
    r
}

/// The client rectangle of a window rectangle (`DefWindowProc`'s
/// `WM_NCCALCSIZE`).
pub fn default_client(rect: Rect, style: u32, ex_style: u32, menu: bool) -> Rect {
    if style & WS_MINIMIZE != 0 {
        return Rect::new(rect.left, rect.top, rect.left, rect.top);
    }
    let i = nc_insets(style, ex_style, menu);
    let mut c = Rect::new(rect.left + i.left, rect.top + i.top, rect.right - i.right, rect.bottom - i.bottom);
    c.right = c.right.max(c.left);
    c.bottom = c.bottom.max(c.top);
    c
}

/// Parameters of `CreateWindowEx`.
pub struct CreateParams {
    pub ex_style: u32,
    pub class: ClassName,
    pub name: String,
    pub style: u32,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub parent: u32,
    pub menu: u32,
    pub instance: u32,
    pub param: u32,
    /// Caller's string pointers, passed through `CREATESTRUCT` when the
    /// encodings agree.
    pub name_ptr: u32,
    pub class_ptr: u32,
    pub enc: Enc,
}

/// Writes `s` in `enc` on the guest stack region `at` and returns the
/// address after it.
fn write_str(mem: &GuestMemory, at: u32, s: &str, enc: Enc) -> Result<u32, Fault> {
    enc.write(mem, at, s)?;
    Ok(at + (enc.len(s) + 1) * enc.unit())
}

/// Sends `WM_NCCALCSIZE(FALSE)` and returns the client rectangle.
fn calc_client_initial(ctx: &mut Ctx, hwnd: u32, rect: Rect) -> Result<Rect, Fault> {
    ctx.with_stack_bytes(16, |ctx, at| {
        rect.write(ctx.mem(), at)?;
        send(ctx, hwnd, WM_NCCALCSIZE, 0, at);
        Rect::read(ctx.mem(), at)
    })
}

pub fn create_window(ctx: &mut Ctx, p: CreateParams) -> Result<u32, Fault> {
    ensure_system_classes(ctx);
    let thread = ctx.thread_id();
    let exe = ctx.process.loader.read().unwrap().exe().map_or(0, |m| m.base);
    let instance = if p.instance == 0 { exe } else { p.instance };
    let mut u = user(ctx);
    let Some(ci) = find_class(&u, &p.class, instance) else {
        drop(u);
        eprintln!("xiii-recomp: CreateWindowEx: window class {:?} not registered", p.class);
        return Ok(ctx.fail(ERROR_CANNOT_FIND_WND_CLASS, 0));
    };
    let class = u.classes[ci].clone();
    let mut style = p.style;
    let mut ex_style = p.ex_style;
    let desktop = u.desktop;
    let (parent, owner) = if style & WS_CHILD != 0 {
        if p.parent == 0 || p.parent == HWND_MESSAGE || !u.windows.contains_key(&p.parent) {
            drop(u);
            return Ok(ctx.fail(ERROR_TLW_WITH_WSCHILD, 0));
        }
        (p.parent, 0)
    } else {
        let owner = if p.parent != 0 && p.parent != HWND_MESSAGE && u.windows.contains_key(&p.parent) {
            u.top_level(p.parent)
        } else {
            0
        };
        (desktop, owner)
    };
    if style & (WS_CHILD | WS_POPUP) == 0 {
        style |= WS_CLIPSIBLINGS | WS_CAPTION;
        ex_style |= WS_EX_WINDOWEDGE;
    }
    if ex_style & WS_EX_DLGMODALFRAME != 0 || style & WS_THICKFRAME != 0 {
        ex_style |= WS_EX_WINDOWEDGE;
    }
    let (mut x, mut y, mut width, mut height) = (p.x, p.y, p.width, p.height);
    if style & WS_CHILD == 0 {
        let mode = u.mode;
        if x as u32 == CW_USEDEFAULT {
            if style & WS_POPUP != 0 {
                x = 0;
                y = 0;
            } else {
                x = 26 + u.cascade;
                y = 26 + u.cascade;
                u.cascade = (u.cascade + 26) % 130;
            }
        }
        if width as u32 == CW_USEDEFAULT {
            if style & WS_POPUP != 0 {
                width = 0;
                height = 0;
            } else {
                width = mode.width as i32 * 3 / 4;
                height = mode.height as i32 * 3 / 4;
            }
        }
    } else {
        if x as u32 == CW_USEDEFAULT {
            x = 0;
            y = 0;
        }
        if width as u32 == CW_USEDEFAULT {
            width = 0;
            height = 0;
        }
    }
    width = width.max(0);
    height = height.max(0);
    let hwnd = u.new_handle();
    let is_child = style & WS_CHILD != 0;
    let rect = Rect::new(x, y, x + width, y + height);
    let extra = class.wnd_extra as usize;
    u.windows.insert(
        hwnd,
        Window {
            hwnd,
            class_atom: class.atom,
            wndproc: class.wndproc,
            unicode: class.unicode,
            style: style & !WS_VISIBLE,
            ex_style,
            parent,
            owner,
            id: if is_child { p.menu } else { 0 },
            menu: if is_child { 0 } else { p.menu },
            instance,
            user_data: 0,
            extra: vec![0; extra],
            text: String::new(),
            rect,
            client: rect,
            thread,
            props: Vec::new(),
            update: None,
            erase: false,
            children: Vec::new(),
            control: Control::None,
            dialog: None,
            font: 0,
            icons: [class.icon, class.icon_small],
            destroying: false,
            restore: None,
            hosted: false,
        },
    );
    if let Some(pw) = u.windows.get_mut(&parent) {
        if is_child {
            pw.children.push(hwnd);
        } else {
            pw.children.insert(0, hwnd);
        }
    }
    u.queue(thread);
    let mode = u.mode;
    drop(u);

    // WM_GETMINMAXINFO before anything else, as Windows sends it.
    if style & WS_THICKFRAME != 0 || style & (WS_POPUP | WS_CHILD) == 0 {
        let (max_w, max_h) = ctx.with_stack_bytes(40, |ctx, at| -> Result<(i32, i32), Fault> {
            let (mw, mh) = (mode.width as i32, mode.height as i32);
            let i = nc_insets(style, ex_style, false);
            let values = [
                0,
                0,
                (mw + i.left + i.right) as u32,
                (mh + i.top + i.bottom) as u32,
                (-i.left) as u32,
                (-i.top) as u32,
                misc::SM_CXMINTRACK_VALUE as u32,
                misc::SM_CYMINTRACK_VALUE as u32,
                (mw + i.left + i.right + 8) as u32,
                (mh + i.top + i.bottom + 8) as u32,
            ];
            write_u32s(ctx.mem(), at, &values)?;
            send(ctx, hwnd, WM_GETMINMAXINFO, 0, at);
            Ok((ctx.mem().read_u32(at + 32)? as i32, ctx.mem().read_u32(at + 36)? as i32))
        })?;
        if width > max_w || height > max_h {
            let mut u = user(ctx);
            if let Some(w) = u.window_mut(hwnd) {
                w.rect.right = w.rect.left + width.min(max_w);
                w.rect.bottom = w.rect.top + height.min(max_h);
                w.client = w.rect;
            }
        }
    }

    let rect = user(ctx).window(hwnd).map(|w| w.rect).unwrap_or(rect);
    let unicode = user(ctx).window(hwnd).is_some_and(|w| w.unicode);
    let enc = if unicode { Enc::W } else { Enc::A };
    let class_name = class.name.clone();
    let name = p.name.clone();
    let strings_size = (name.len() as u32 + class_name.len() as u32 + 2) * 2 + 8;
    let created = ctx.with_stack_bytes(48 + strings_size, |ctx, cs| -> Result<bool, Fault> {
        let mem = ctx.mem();
        let name_ptr = if p.enc == enc && p.name_ptr >= 0x1_0000 {
            p.name_ptr
        } else if p.name_ptr == 0 {
            0
        } else {
            let at = cs + 48;
            write_str(mem, at, &name, enc)?;
            at
        };
        let class_ptr = if p.enc == enc || p.class_ptr < 0x1_0000 {
            p.class_ptr
        } else {
            let at = cs + 48 + (name.len() as u32 + 1) * 2 + 4;
            write_str(mem, at, &class_name, enc)?;
            at
        };
        write_u32s(
            mem,
            cs,
            &[
                p.param,
                instance,
                p.menu,
                p.parent,
                rect.height() as u32,
                rect.width() as u32,
                rect.top as u32,
                rect.left as u32,
                style & !WS_VISIBLE,
                name_ptr,
                class_ptr,
                ex_style,
            ],
        )?;
        if send(ctx, hwnd, WM_NCCREATE, 0, cs) == 0 {
            return Ok(false);
        }
        if !window_exists(ctx, hwnd) {
            return Ok(false);
        }
        let client = calc_client_initial(ctx, hwnd, rect)?;
        if let Some(w) = user(ctx).window_mut(hwnd) {
            w.client = client;
        }
        Ok(send(ctx, hwnd, WM_CREATE, 0, cs) != u32::MAX)
    })?;
    if !created {
        if window_exists(ctx, hwnd) {
            destroy_window(ctx, hwnd);
        }
        return Ok(0);
    }
    let Some((client, id)) = user(ctx).window(hwnd).map(|w| (w.client, w.id)) else { return Ok(0) };
    send(ctx, hwnd, WM_SIZE, SIZE_RESTORED, make_long(client.width(), client.height()));
    send(ctx, hwnd, WM_MOVE, 0, make_long(client.left, client.top));
    if is_child && ex_style & WS_EX_NOPARENTNOTIFY == 0 {
        send(ctx, parent, WM_PARENTNOTIFY, make_long(WM_CREATE as i32, id as i32), hwnd);
    }
    if !window_exists(ctx, hwnd) {
        return Ok(0);
    }
    if style & WS_VISIBLE != 0 {
        let cmd = if style & WS_MAXIMIZE != 0 {
            SW_SHOWMAXIMIZED
        } else if style & WS_MINIMIZE != 0 {
            SW_SHOWMINIMIZED
        } else {
            SW_SHOW
        };
        show_window(ctx, hwnd, cmd);
    }
    Ok(hwnd)
}

pub fn window_exists(ctx: &Ctx, hwnd: u32) -> bool {
    let u = user(ctx);
    hwnd != 0 && u.windows.contains_key(&hwnd)
}

#[allow(clippy::too_many_arguments)]
fn create_window_ex(
    ctx: &mut Ctx,
    enc: Enc,
    ex_style: u32,
    class: u32,
    name: u32,
    style: u32,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    parent: u32,
    menu: u32,
    instance: u32,
    param: u32,
) -> Result<u32, Fault> {
    let class_name = ClassName::read(ctx.mem(), class, enc)?;
    let text = if name == 0 {
        String::new()
    } else if name < 0x1_0000 {
        format!("#{name}")
    } else {
        enc.read(ctx.mem(), name)?
    };
    create_window(
        ctx,
        CreateParams {
            ex_style,
            class: class_name,
            name: text,
            style,
            x,
            y,
            width,
            height,
            parent,
            menu,
            instance,
            param,
            name_ptr: name,
            class_ptr: class,
            enc,
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn create_window_ex_a(
    ctx: &mut Ctx,
    ex_style: u32,
    class: u32,
    name: u32,
    style: u32,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    parent: u32,
    menu: u32,
    instance: u32,
    param: u32,
) -> Result<u32, Fault> {
    create_window_ex(ctx, Enc::A, ex_style, class, name, style, x, y, width, height, parent, menu, instance, param)
}

#[allow(clippy::too_many_arguments)]
fn create_window_ex_w(
    ctx: &mut Ctx,
    ex_style: u32,
    class: u32,
    name: u32,
    style: u32,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    parent: u32,
    menu: u32,
    instance: u32,
    param: u32,
) -> Result<u32, Fault> {
    create_window_ex(ctx, Enc::W, ex_style, class, name, style, x, y, width, height, parent, menu, instance, param)
}

/// Sends `WM_DESTROY` to `hwnd` and then to its children.
fn send_destroy(ctx: &mut Ctx, hwnd: u32) {
    if let Some(w) = user(ctx).window_mut(hwnd) {
        w.destroying = true;
    }
    send(ctx, hwnd, WM_DESTROY, 0, 0);
    let children = user(ctx).window(hwnd).map(|w| w.children.clone()).unwrap_or_default();
    for child in children {
        send_destroy(ctx, child);
    }
}

/// Removes a window and everything that refers to it, without messages.
pub fn unlink_window(u: &mut UserState, hwnd: u32) -> Vec<u32> {
    let mut removed = Vec::new();
    let Some(w) = u.windows.remove(&hwnd) else { return removed };
    removed.push(hwnd);
    for child in w.children {
        removed.extend(unlink_window(u, child));
    }
    if let Some(p) = u.windows.get_mut(&w.parent) {
        p.children.retain(|&c| c != hwnd);
    }
    for other in u.windows.values_mut() {
        if other.owner == hwnd {
            other.owner = 0;
        }
    }
    let input = &mut u.input;
    for slot in [&mut input.focus, &mut input.capture, &mut input.active] {
        if *slot == hwnd {
            *slot = 0;
        }
    }
    u.timers.retain(|t| t.hwnd != hwnd);
    removed
}

/// Destroys every window of a thread that ended, as Windows does, without
/// calling their window procedures.
pub fn thread_exited(process: &super::super::Process, thread: u32) {
    let removed = {
        let mut u = process.ui.user.lock().unwrap();
        let roots: Vec<u32> = u
            .windows
            .values()
            .filter(|w| w.thread == thread && w.hwnd != u.desktop)
            .filter(|w| !u.windows.get(&w.parent).is_some_and(|p| p.thread == thread))
            .map(|w| w.hwnd)
            .collect();
        let mut removed = Vec::new();
        for root in roots {
            removed.extend(unlink_window(&mut u, root));
        }
        u.queues.remove(&thread);
        u.timers.retain(|t| t.thread != thread);
        removed
    };
    for hwnd in removed {
        host::destroy_window(hwnd);
        process.ui.gdi.lock().unwrap().window_destroyed(hwnd);
    }
    process.ui.wake.notify_all();
}

/// Sends `WM_NCDESTROY` to the children of `hwnd`, then to `hwnd`, and
/// removes them.
fn free_window(ctx: &mut Ctx, hwnd: u32) {
    let children = user(ctx).window(hwnd).map(|w| w.children.clone()).unwrap_or_default();
    for child in children {
        free_window(ctx, child);
    }
    send(ctx, hwnd, WM_NCDESTROY, 0, 0);
    let removed = unlink_window(&mut user(ctx), hwnd);
    for h in removed {
        host::destroy_window(h);
        ctx.process.ui.gdi.lock().unwrap().window_destroyed(h);
    }
}

pub fn destroy_window(ctx: &mut Ctx, hwnd: u32) -> bool {
    let info = {
        let u = user(ctx);
        u.window(hwnd).filter(|_| hwnd != u.desktop).map(|w| (w.thread, w.is_child(), w.ex_style, w.parent, w.id, w.visible()))
    };
    let Some((thread, is_child, ex_style, parent, id, visible)) = info else {
        return ctx.fail(ERROR_INVALID_WINDOW_HANDLE, false);
    };
    if thread != ctx.thread_id() {
        return ctx.fail(ERROR_ACCESS_DENIED, false);
    }
    let owned: Vec<u32> = user(ctx).windows.values().filter(|w| w.owner == hwnd).map(|w| w.hwnd).collect();
    for w in owned {
        destroy_window(ctx, w);
    }
    if is_child && ex_style & WS_EX_NOPARENTNOTIFY == 0 {
        send(ctx, parent, WM_PARENTNOTIFY, make_long(WM_DESTROY as i32, id as i32), hwnd);
    }
    if visible && window_exists(ctx, hwnd) {
        let flags = SWP_HIDEWINDOW | SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOMOVE | SWP_NOSIZE;
        set_window_pos(ctx, hwnd, 0, 0, 0, 0, 0, flags);
    }
    if !window_exists(ctx, hwnd) {
        return true;
    }
    let was_active = user(ctx).input.active == hwnd;
    if was_active {
        input::activate_other(ctx, hwnd);
    }
    {
        let mut u = user(ctx);
        let subtree = u.subtree(hwnd);
        if subtree.contains(&u.input.focus) {
            u.input.focus = 0;
        }
        if subtree.contains(&u.input.capture) {
            u.input.capture = 0;
        }
    }
    send_destroy(ctx, hwnd);
    free_window(ctx, hwnd);
    wake(ctx);
    true
}

fn destroy_window_import(ctx: &mut Ctx, hwnd: u32) -> bool {
    destroy_window(ctx, hwnd)
}

/// Brings the host window of a top-level window up to date.
pub fn sync_host(ctx: &Ctx, hwnd: u32) {
    let spec = {
        let mut u = user(ctx);
        let top = u.top_level(hwnd);
        let desktop = u.desktop;
        let mode = u.mode;
        let visible = u.really_visible(top);
        let client = u.screen_client(top);
        let Some(w) = u.window_mut(top) else { return };
        if w.parent != desktop || w.is_child() || (!visible && !w.hosted) {
            return;
        }
        w.hosted = true;
        let caption = w.style & WS_CAPTION == WS_CAPTION;
        let fullscreen = !caption
            && w.rect.left <= 0
            && w.rect.top <= 0
            && w.rect.right >= mode.width as i32
            && w.rect.bottom >= mode.height as i32;
        host::WindowSpec {
            hwnd: top,
            title: w.text.clone(),
            x: client.left,
            y: client.top,
            width: client.width().max(1) as u32,
            height: client.height().max(1) as u32,
            caption,
            resizable: w.style & WS_THICKFRAME != 0,
            visible: visible && w.style & WS_MINIMIZE == 0,
            minimized: visible && w.style & WS_MINIMIZE != 0,
            fullscreen,
        }
    };
    host::sync_window(spec);
}

/// Resynchronizes every host window, after a display mode change.
pub fn sync_all_hosts(ctx: &Ctx) {
    let tops: Vec<u32> = {
        let u = user(ctx);
        u.windows.values().filter(|w| w.hosted).map(|w| w.hwnd).collect()
    };
    for top in tops {
        sync_host(ctx, top);
    }
}

/// Moves `hwnd` within its parent's z-order.
fn reorder(u: &mut UserState, hwnd: u32, after: u32) {
    let Some(parent) = u.window(hwnd).map(|w| w.parent) else { return };
    let Some(p) = u.windows.get_mut(&parent) else { return };
    p.children.retain(|&c| c != hwnd);
    let pos = match after {
        HWND_TOP | HWND_TOPMOST | HWND_NOTOPMOST => 0,
        HWND_BOTTOM => p.children.len(),
        sibling => p.children.iter().position(|&c| c == sibling).map_or(0, |i| i + 1),
    };
    p.children.insert(pos, hwnd);
}

#[allow(clippy::too_many_arguments)]
pub fn set_window_pos(ctx: &mut Ctx, hwnd: u32, after: u32, x: i32, y: i32, cx: i32, cy: i32, flags: u32) -> bool {
    let snapshot = {
        let u = user(ctx);
        u.window(hwnd).filter(|_| hwnd != u.desktop).map(|w| (w.rect, w.client, w.visible(), w.is_child(), w.style))
    };
    let Some((old_rect, old_client, visible, is_child, _)) = snapshot else {
        return ctx.fail(ERROR_INVALID_WINDOW_HANDLE, false);
    };
    let mut flags = flags & !(SWP_NOCLIENTSIZE | SWP_NOCLIENTMOVE);
    if visible {
        flags &= !SWP_SHOWWINDOW;
    } else {
        flags &= !SWP_HIDEWINDOW;
    }
    let (cx, cy) = (cx.max(0), cy.max(0));
    if flags & SWP_NOSIZE == 0 && cx == old_rect.width() && cy == old_rect.height() {
        flags |= SWP_NOSIZE;
    }
    if flags & SWP_NOMOVE == 0 && x == old_rect.left && y == old_rect.top {
        flags |= SWP_NOMOVE;
    }
    if after == hwnd {
        flags |= SWP_NOZORDER;
    }
    let wp_result = ctx.with_stack_bytes(28 + 52, |ctx, wp| -> Result<Option<(Rect, Rect, u32, u32)>, Fault> {
        write_u32s(ctx.mem(), wp, &[hwnd, after, x as u32, y as u32, cx as u32, cy as u32, flags])?;
        if flags & SWP_NOSENDCHANGING == 0 {
            send(ctx, hwnd, WM_WINDOWPOSCHANGING, 0, wp);
        }
        if !window_exists(ctx, hwnd) {
            return Ok(None);
        }
        let mem = ctx.mem();
        let after = mem.read_u32(wp + 4)?;
        let (nx, ny) = (mem.read_u32(wp + 8)? as i32, mem.read_u32(wp + 12)? as i32);
        let (ncx, ncy) = (mem.read_u32(wp + 16)? as i32, mem.read_u32(wp + 20)? as i32);
        let flags = mem.read_u32(wp + 24)?;
        let mut rect = old_rect;
        if flags & SWP_NOMOVE == 0 {
            rect = rect.offset(nx - rect.left, ny - rect.top);
        }
        if flags & SWP_NOSIZE == 0 {
            rect.right = rect.left + ncx.max(0);
            rect.bottom = rect.top + ncy.max(0);
        }
        let client = if flags & SWP_NOSIZE == 0 || flags & SWP_FRAMECHANGED != 0 {
            let params = wp + 28;
            rect.write(mem, params)?;
            old_rect.write(mem, params + 16)?;
            old_client.write(mem, params + 32)?;
            mem.write_u32(params + 48, wp)?;
            send(ctx, hwnd, WM_NCCALCSIZE, 1, params);
            Rect::read(ctx.mem(), params)?
        } else {
            old_client.offset(rect.left - old_rect.left, rect.top - old_rect.top)
        };
        Ok(Some((rect, client, flags, after)))
    });
    let Ok(Some((rect, client, mut flags, after))) = wp_result else {
        return false;
    };
    if client.width() == old_client.width() && client.height() == old_client.height() {
        flags |= SWP_NOCLIENTSIZE;
    }
    if client.left == old_client.left && client.top == old_client.top {
        flags |= SWP_NOCLIENTMOVE;
    }
    let showing = flags & SWP_SHOWWINDOW != 0;
    let hiding = flags & SWP_HIDEWINDOW != 0;
    {
        let mut u = user(ctx);
        let Some(w) = u.window_mut(hwnd) else { return false };
        w.rect = rect;
        w.client = client;
        if showing {
            w.style |= WS_VISIBLE;
        }
        if hiding {
            w.style &= !WS_VISIBLE;
        }
        let now_visible = w.visible();
        let resized = flags & SWP_NOCLIENTSIZE == 0;
        if now_visible && (showing || resized || flags & SWP_FRAMECHANGED != 0) {
            let size = client;
            w.update = Some(Rect::new(0, 0, size.width(), size.height()));
            w.erase = true;
        }
        if !now_visible {
            w.update = None;
        }
        if flags & SWP_NOZORDER == 0 {
            reorder(&mut u, hwnd, after);
        }
        if showing {
            // Children that were already marked visible become visible too.
            for child in u.subtree(hwnd).into_iter().skip(1) {
                if let Some(c) = u.window_mut(child)
                    && c.visible()
                {
                    let (w, h) = c.client_size();
                    c.update = Some(Rect::new(0, 0, w, h));
                    c.erase = true;
                }
            }
        }
    }
    if hiding {
        let (active, focus) = {
            let u = user(ctx);
            let sub = u.subtree(hwnd);
            (u.input.active == hwnd, sub.contains(&u.input.focus))
        };
        if active {
            input::activate_other(ctx, hwnd);
        } else if focus && is_child {
            let parent = user(ctx).window(hwnd).map_or(0, |w| w.parent);
            input::set_focus(ctx, parent);
        }
    }
    if showing && !is_child && flags & SWP_NOACTIVATE == 0 {
        input::set_active(ctx, hwnd, false);
    }
    if !window_exists(ctx, hwnd) {
        return true;
    }
    let _ = ctx.with_stack_bytes(28, |ctx, wp| -> Result<(), Fault> {
        write_u32s(
            ctx.mem(),
            wp,
            &[hwnd, after, rect.left as u32, rect.top as u32, rect.width() as u32, rect.height() as u32, flags],
        )?;
        send(ctx, hwnd, WM_WINDOWPOSCHANGED, 0, wp);
        Ok(())
    });
    sync_host(ctx, hwnd);
    wake(ctx);
    true
}

#[allow(clippy::too_many_arguments)]
fn set_window_pos_import(ctx: &mut Ctx, hwnd: u32, after: u32, x: i32, y: i32, cx: i32, cy: i32, flags: u32) -> bool {
    set_window_pos(ctx, hwnd, after, x, y, cx, cy, flags)
}

fn move_window(ctx: &mut Ctx, hwnd: u32, x: i32, y: i32, width: i32, height: i32, repaint: bool) -> bool {
    let flags = SWP_NOZORDER | SWP_NOACTIVATE | if repaint { 0 } else { SWP_NOREDRAW };
    set_window_pos(ctx, hwnd, 0, x, y, width, height, flags)
}

fn bring_window_to_top(ctx: &mut Ctx, hwnd: u32) -> bool {
    set_window_pos(ctx, hwnd, HWND_TOP, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE)
}

/// Work area for maximized windows: the whole guest screen.
fn work_area(ctx: &Ctx) -> Rect {
    let mode = user(ctx).mode;
    Rect::new(0, 0, mode.width as i32, mode.height as i32)
}

pub fn show_window(ctx: &mut Ctx, hwnd: u32, cmd: u32) -> bool {
    let info = {
        let u = user(ctx);
        u.window(hwnd).filter(|_| hwnd != u.desktop).map(|w| (w.visible(), w.style, w.ex_style, w.is_child(), w.rect, w.restore, w.menu != 0))
    };
    let Some((was_visible, style, ex_style, is_child, rect, restore, menu)) = info else {
        return ctx.fail(ERROR_INVALID_WINDOW_HANDLE, false);
    };
    let mut swp;
    let mut new_rect = rect;
    let mut new_style = style;
    let minimized = style & WS_MINIMIZE != 0;
    let maximized = style & WS_MAXIMIZE != 0;
    match cmd {
        SW_HIDE => {
            if !was_visible {
                return false;
            }
            swp = SWP_HIDEWINDOW | SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE | SWP_NOZORDER;
        }
        SW_SHOWMINNOACTIVE | SW_MINIMIZE | SW_FORCEMINIMIZE | SW_SHOWMINIMIZED => {
            swp = SWP_SHOWWINDOW | SWP_FRAMECHANGED;
            if cmd != SW_SHOWMINIMIZED {
                swp |= SWP_NOACTIVATE | SWP_NOZORDER;
            }
            if !minimized {
                swp |= SWP_STATECHANGED;
                new_style = (style | WS_MINIMIZE) & !WS_MAXIMIZE;
                new_rect = Rect::new(-32000, -32000, -32000 + 160, -32000 + 24);
            } else {
                swp |= SWP_NOSIZE | SWP_NOMOVE;
            }
        }
        SW_SHOWMAXIMIZED => {
            swp = SWP_SHOWWINDOW | SWP_FRAMECHANGED;
            if !maximized {
                swp |= SWP_STATECHANGED;
                new_style = (style | WS_MAXIMIZE) & !WS_MINIMIZE;
                let area = work_area(ctx);
                let i = nc_insets(new_style, ex_style, menu);
                new_rect = Rect::new(area.left - i.left, area.top - i.top, area.right + i.right, area.bottom + i.bottom);
            } else {
                swp |= SWP_NOSIZE | SWP_NOMOVE;
            }
        }
        SW_SHOWNA => {
            swp = SWP_SHOWWINDOW | SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE;
            if is_child {
                swp |= SWP_NOZORDER;
            }
        }
        SW_SHOW => {
            if was_visible {
                return true;
            }
            swp = SWP_SHOWWINDOW | SWP_NOSIZE | SWP_NOMOVE;
            if is_child {
                swp |= SWP_NOACTIVATE | SWP_NOZORDER;
            }
        }
        _ => {
            // SW_SHOWNORMAL, SW_RESTORE, SW_SHOWDEFAULT, SW_SHOWNOACTIVATE.
            swp = SWP_SHOWWINDOW;
            if cmd == SW_SHOWNOACTIVATE {
                swp |= SWP_NOACTIVATE | SWP_NOZORDER;
            }
            if minimized || maximized {
                swp |= SWP_FRAMECHANGED | SWP_STATECHANGED;
                new_style = style & !(WS_MINIMIZE | WS_MAXIMIZE);
                new_rect = restore.unwrap_or(rect);
            } else {
                if was_visible && cmd != SW_RESTORE {
                    return true;
                }
                swp |= SWP_NOSIZE | SWP_NOMOVE;
            }
            if is_child {
                swp |= SWP_NOACTIVATE | SWP_NOZORDER;
            }
        }
    }
    let showing = cmd != SW_HIDE;
    if showing != was_visible {
        send(ctx, hwnd, WM_SHOWWINDOW, u32::from(showing), 0);
        if !window_exists(ctx, hwnd) {
            return was_visible;
        }
    }
    if new_style != style {
        let mut u = user(ctx);
        if let Some(w) = u.window_mut(hwnd) {
            if style & (WS_MINIMIZE | WS_MAXIMIZE) == 0 {
                w.restore = Some(w.rect);
            }
            w.style = new_style;
        }
    }
    set_window_pos(ctx, hwnd, HWND_TOP, new_rect.left, new_rect.top, new_rect.width(), new_rect.height(), swp);
    // SetWindowPos only activates a window it shows; a window that was
    // already visible (minimised windows are) is activated by the commands
    // that activate, such as SW_RESTORE.
    if was_visible && showing && !is_child && swp & SWP_NOACTIVATE == 0 && window_exists(ctx, hwnd) {
        input::set_active(ctx, hwnd, false);
    }
    was_visible
}

fn show_window_import(ctx: &mut Ctx, hwnd: u32, cmd: u32) -> bool {
    show_window(ctx, hwnd, cmd)
}

fn begin_defer_window_pos(ctx: &mut Ctx, _count: i32) -> u32 {
    let mut u = user(ctx);
    let h = u.new_handle();
    u.defer.insert(h, Vec::new());
    h
}

#[allow(clippy::too_many_arguments)]
fn defer_window_pos(ctx: &mut Ctx, hdwp: u32, hwnd: u32, after: u32, x: i32, y: i32, cx: i32, cy: i32, flags: u32) -> u32 {
    let mut u = user(ctx);
    match u.defer.get_mut(&hdwp) {
        Some(list) => {
            list.push((hwnd, after, x, y, cx, cy, flags));
            hdwp
        }
        None => 0,
    }
}

fn end_defer_window_pos(ctx: &mut Ctx, hdwp: u32) -> bool {
    let Some(list) = user(ctx).defer.remove(&hdwp) else { return false };
    for (hwnd, after, x, y, cx, cy, flags) in list {
        set_window_pos(ctx, hwnd, after, x, y, cx, cy, flags);
    }
    true
}

fn get_window_rect(ctx: &mut Ctx, hwnd: u32, out: u32) -> Result<bool, Fault> {
    let rect = {
        let u = user(ctx);
        u.window(hwnd).map(|_| u.screen_rect(hwnd))
    };
    match rect {
        Some(r) => r.write(ctx.mem(), out).map(|_| true),
        None => Ok(ctx.fail(ERROR_INVALID_WINDOW_HANDLE, false)),
    }
}

fn get_client_rect(ctx: &mut Ctx, hwnd: u32, out: u32) -> Result<bool, Fault> {
    let size = user(ctx).window(hwnd).map(|w| w.client_size());
    match size {
        Some((w, h)) => Rect::new(0, 0, w, h).write(ctx.mem(), out).map(|_| true),
        None => Ok(ctx.fail(ERROR_INVALID_WINDOW_HANDLE, false)),
    }
}

fn origin_or_screen(u: &UserState, hwnd: u32) -> Option<(i32, i32)> {
    if hwnd == 0 {
        return Some((0, 0));
    }
    u.window(hwnd).map(|_| u.client_origin(hwnd))
}

fn client_to_screen(ctx: &mut Ctx, hwnd: u32, point: u32) -> Result<bool, Fault> {
    let origin = origin_or_screen(&user(ctx), hwnd);
    let Some((ox, oy)) = origin.filter(|_| hwnd != 0) else { return Ok(ctx.fail(ERROR_INVALID_WINDOW_HANDLE, false)) };
    let mem = ctx.mem();
    mem.write_u32(point, (mem.read_u32(point)? as i32 + ox) as u32)?;
    mem.write_u32(point + 4, (mem.read_u32(point + 4)? as i32 + oy) as u32)?;
    Ok(true)
}

fn screen_to_client(ctx: &mut Ctx, hwnd: u32, point: u32) -> Result<bool, Fault> {
    let origin = origin_or_screen(&user(ctx), hwnd);
    let Some((ox, oy)) = origin.filter(|_| hwnd != 0) else { return Ok(ctx.fail(ERROR_INVALID_WINDOW_HANDLE, false)) };
    let mem = ctx.mem();
    mem.write_u32(point, (mem.read_u32(point)? as i32 - ox) as u32)?;
    mem.write_u32(point + 4, (mem.read_u32(point + 4)? as i32 - oy) as u32)?;
    Ok(true)
}

fn map_window_points(ctx: &mut Ctx, from: u32, to: u32, points: u32, count: u32) -> Result<u32, Fault> {
    let (a, b) = {
        let u = user(ctx);
        (origin_or_screen(&u, from), origin_or_screen(&u, to))
    };
    let (Some((fx, fy)), Some((tx, ty))) = (a, b) else {
        return Ok(ctx.fail(ERROR_INVALID_WINDOW_HANDLE, 0));
    };
    let (dx, dy) = (fx - tx, fy - ty);
    let mem = ctx.mem();
    for i in 0..count {
        let p = points + 8 * i;
        mem.write_u32(p, (mem.read_u32(p)? as i32 + dx) as u32)?;
        mem.write_u32(p + 4, (mem.read_u32(p + 4)? as i32 + dy) as u32)?;
    }
    Ok(make_long(dx, dy))
}

fn adjust_window_rect_ex(ctx: &mut Ctx, rect: u32, style: u32, menu: bool, ex_style: u32) -> Result<bool, Fault> {
    let r = Rect::read(ctx.mem(), rect)?;
    let i = nc_insets(style, ex_style, menu);
    Rect::new(r.left - i.left, r.top - i.top, r.right + i.right, r.bottom + i.bottom).write(ctx.mem(), rect)?;
    Ok(true)
}

fn adjust_window_rect(ctx: &mut Ctx, rect: u32, style: u32, menu: bool) -> Result<bool, Fault> {
    adjust_window_rect_ex(ctx, rect, style, menu, 0)
}

fn get_window_long(ctx: &mut Ctx, hwnd: u32, index: i32) -> u32 {
    let u = user(ctx);
    let Some(w) = u.window(hwnd) else {
        drop(u);
        return ctx.fail(ERROR_INVALID_WINDOW_HANDLE, 0);
    };
    match index {
        GWL_WNDPROC => w.wndproc,
        GWL_HINSTANCE => w.instance,
        GWL_HWNDPARENT => {
            if w.is_child() {
                w.parent
            } else {
                w.owner
            }
        }
        GWL_ID => {
            if w.is_child() {
                w.id
            } else {
                w.menu
            }
        }
        GWL_STYLE => w.style,
        GWL_EXSTYLE => w.ex_style,
        GWL_USERDATA => w.user_data,
        i if i >= 0 && (i as usize) + 4 <= w.extra.len() => {
            let i = i as usize;
            u32::from_le_bytes(w.extra[i..i + 4].try_into().unwrap())
        }
        _ => {
            drop(u);
            ctx.fail(ERROR_INVALID_INDEX, 0)
        }
    }
}

/// Reads 4 extra bytes of a window (dialog fields and `cbWndExtra`).
pub fn extra_u32(w: &Window, offset: u32) -> u32 {
    let o = offset as usize;
    w.extra.get(o..o + 4).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()))
}

pub fn set_extra_u32(w: &mut Window, offset: u32, value: u32) -> u32 {
    let o = offset as usize;
    match w.extra.get_mut(o..o + 4) {
        Some(b) => {
            let old = u32::from_le_bytes((&*b).try_into().unwrap());
            b.copy_from_slice(&value.to_le_bytes());
            old
        }
        None => 0,
    }
}

/// Changes `GWL_STYLE` or `GWL_EXSTYLE` with `WM_STYLECHANGING` and
/// `WM_STYLECHANGED`.
fn change_style(ctx: &mut Ctx, hwnd: u32, index: i32, value: u32) -> u32 {
    let old = {
        let u = user(ctx);
        u.window(hwnd).map(|w| if index == GWL_STYLE { w.style } else { w.ex_style })
    };
    let Some(old) = old else { return 0 };
    let new = ctx
        .with_stack_bytes(8, |ctx, ss| -> Result<u32, Fault> {
            write_u32s(ctx.mem(), ss, &[old, value])?;
            send(ctx, hwnd, WM_STYLECHANGING, index as u32, ss);
            let new = ctx.mem().read_u32(ss + 4)?;
            if let Some(w) = user(ctx).window_mut(hwnd) {
                if index == GWL_STYLE {
                    w.style = new;
                } else {
                    w.ex_style = new;
                }
            }
            send(ctx, hwnd, WM_STYLECHANGED, index as u32, ss);
            Ok(new)
        })
        .unwrap_or(value);
    let _ = new;
    sync_host(ctx, hwnd);
    old
}

/// Style, extended style and rectangle of a window before a full-screen
/// Direct3D device took it over.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WindowedState {
    pub hwnd: u32,
    style: u32,
    ex_style: u32,
    rect: Rect,
}

/// What a full-screen Direct3D device does to its window: the frame goes,
/// and the window becomes a topmost popup covering the `width`×`height`
/// screen. Returns what `leave_fullscreen` restores.
pub fn enter_fullscreen(ctx: &mut Ctx, hwnd: u32, width: u32, height: u32) -> Option<WindowedState> {
    let saved = user(ctx).window(hwnd).map(|w| WindowedState { hwnd, style: w.style, ex_style: w.ex_style, rect: w.rect })?;
    let style = (saved.style | WS_POPUP | WS_SYSMENU) & !(WS_CAPTION | WS_THICKFRAME);
    let ex_style = saved.ex_style & !(WS_EX_WINDOWEDGE | WS_EX_CLIENTEDGE);
    change_style(ctx, hwnd, GWL_STYLE, style);
    change_style(ctx, hwnd, GWL_EXSTYLE, ex_style);
    set_window_pos(ctx, hwnd, HWND_TOPMOST, 0, 0, width as i32, height as i32, SWP_FRAMECHANGED | SWP_SHOWWINDOW | SWP_NOACTIVATE);
    Some(saved)
}

/// Gives a window back the style and place it had before `enter_fullscreen`.
pub fn leave_fullscreen(ctx: &mut Ctx, saved: WindowedState) {
    if !window_exists(ctx, saved.hwnd) {
        return;
    }
    change_style(ctx, saved.hwnd, GWL_STYLE, saved.style);
    change_style(ctx, saved.hwnd, GWL_EXSTYLE, saved.ex_style);
    let r = saved.rect;
    set_window_pos(ctx, saved.hwnd, HWND_NOTOPMOST, r.left, r.top, r.width(), r.height(), SWP_FRAMECHANGED | SWP_NOACTIVATE);
}

fn set_window_long(ctx: &mut Ctx, hwnd: u32, index: i32, value: u32, enc: Enc) -> u32 {
    if !window_exists(ctx, hwnd) || hwnd == user(ctx).desktop {
        return ctx.fail(ERROR_INVALID_WINDOW_HANDLE, 0);
    }
    if index == GWL_STYLE || index == GWL_EXSTYLE {
        return change_style(ctx, hwnd, index, value);
    }
    let mut u = user(ctx);
    let desktop = u.desktop;
    let is_child = u.window(hwnd).is_some_and(|w| w.is_child());
    let owner = if index == GWL_HWNDPARENT && !is_child && value != 0 { u.top_level(value) } else { value };
    let w = u.window_mut(hwnd).unwrap();
    match index {
        GWL_WNDPROC => {
            w.unicode = enc == Enc::W;
            std::mem::replace(&mut w.wndproc, value)
        }
        GWL_HINSTANCE => std::mem::replace(&mut w.instance, value),
        GWL_ID => {
            if w.is_child() {
                std::mem::replace(&mut w.id, value)
            } else {
                std::mem::replace(&mut w.menu, value)
            }
        }
        GWL_USERDATA => std::mem::replace(&mut w.user_data, value),
        GWL_HWNDPARENT => {
            if w.is_child() {
                w.parent
            } else {
                let _ = desktop;
                std::mem::replace(&mut w.owner, owner)
            }
        }
        i if i >= 0 && (i as usize) + 4 <= w.extra.len() => set_extra_u32(w, i as u32, value),
        _ => {
            drop(u);
            ctx.fail(ERROR_INVALID_INDEX, 0)
        }
    }
}

fn set_window_long_a(ctx: &mut Ctx, hwnd: u32, index: i32, value: u32) -> u32 {
    set_window_long(ctx, hwnd, index, value, Enc::A)
}

fn set_window_long_w(ctx: &mut Ctx, hwnd: u32, index: i32, value: u32) -> u32 {
    set_window_long(ctx, hwnd, index, value, Enc::W)
}

fn get_parent(ctx: &mut Ctx, hwnd: u32) -> u32 {
    let u = user(ctx);
    match u.window(hwnd) {
        Some(w) if w.is_child() => w.parent,
        Some(w) if w.style & WS_POPUP != 0 => w.owner,
        Some(_) => 0,
        None => {
            drop(u);
            ctx.fail(ERROR_INVALID_WINDOW_HANDLE, 0)
        }
    }
}

fn set_parent(ctx: &mut Ctx, hwnd: u32, parent: u32) -> u32 {
    let mut u = user(ctx);
    let desktop = u.desktop;
    let new_parent = if parent == 0 { desktop } else { parent };
    if u.window(hwnd).is_none() || u.window(new_parent).is_none() || u.is_self_or_ancestor(hwnd, new_parent) {
        drop(u);
        return ctx.fail(ERROR_INVALID_WINDOW_HANDLE, 0);
    }
    let old = u.window(hwnd).unwrap().parent;
    if let Some(p) = u.windows.get_mut(&old) {
        p.children.retain(|&c| c != hwnd);
    }
    if let Some(p) = u.windows.get_mut(&new_parent) {
        p.children.insert(0, hwnd);
    }
    let w = u.window_mut(hwnd).unwrap();
    w.parent = new_parent;
    if new_parent != desktop {
        w.owner = 0;
    }
    drop(u);
    sync_host(ctx, hwnd);
    if old == desktop { 0 } else { old }
}

fn get_ancestor(ctx: &mut Ctx, hwnd: u32, flags: u32) -> u32 {
    let u = user(ctx);
    if u.window(hwnd).is_none() || hwnd == u.desktop {
        return 0;
    }
    match flags {
        1 => u.window(hwnd).map_or(0, |w| w.parent),
        2 => u.top_level(hwnd),
        _ => {
            let mut h = u.top_level(hwnd);
            while let Some(owner) = u.window(h).map(|w| w.owner).filter(|&o| o != 0) {
                h = owner;
            }
            h
        }
    }
}

fn get_window(ctx: &mut Ctx, hwnd: u32, cmd: u32) -> u32 {
    let u = user(ctx);
    let Some(w) = u.window(hwnd) else {
        drop(u);
        return ctx.fail(ERROR_INVALID_WINDOW_HANDLE, 0);
    };
    let siblings = u.window(w.parent).map(|p| p.children.clone()).unwrap_or_default();
    let pos = siblings.iter().position(|&c| c == hwnd);
    match cmd {
        GW_HWNDFIRST => siblings.first().copied().unwrap_or(0),
        GW_HWNDLAST => siblings.last().copied().unwrap_or(0),
        GW_HWNDNEXT => pos.and_then(|i| siblings.get(i + 1)).copied().unwrap_or(0),
        GW_HWNDPREV => pos.and_then(|i| i.checked_sub(1)).and_then(|i| siblings.get(i)).copied().unwrap_or(0),
        GW_OWNER => w.owner,
        GW_CHILD => w.children.first().copied().unwrap_or(0),
        _ => 0,
    }
}

fn get_top_window(ctx: &mut Ctx, hwnd: u32) -> u32 {
    let u = user(ctx);
    let h = if hwnd == 0 { u.desktop } else { hwnd };
    u.window(h).and_then(|w| w.children.first().copied()).unwrap_or(0)
}

fn get_desktop_window(ctx: &mut Ctx) -> u32 {
    user(ctx).desktop
}

fn is_window(ctx: &mut Ctx, hwnd: u32) -> bool {
    hwnd != 0 && window_exists(ctx, hwnd)
}

fn is_child(ctx: &mut Ctx, parent: u32, hwnd: u32) -> bool {
    let u = user(ctx);
    let mut h = hwnd;
    while let Some(w) = u.window(h) {
        if !w.is_child() {
            return false;
        }
        if w.parent == parent {
            return true;
        }
        h = w.parent;
    }
    false
}

fn is_window_visible(ctx: &mut Ctx, hwnd: u32) -> bool {
    user(ctx).really_visible(hwnd)
}

fn is_window_enabled(ctx: &mut Ctx, hwnd: u32) -> bool {
    user(ctx).window(hwnd).is_some_and(|w| w.style & WS_DISABLED == 0)
}

/// Returns whether the window was disabled before.
fn enable_window(ctx: &mut Ctx, hwnd: u32, enable: bool) -> bool {
    let was_disabled = {
        let mut u = user(ctx);
        let Some(w) = u.window_mut(hwnd) else { return false };
        let was = w.style & WS_DISABLED != 0;
        if enable {
            w.style &= !WS_DISABLED;
        } else {
            w.style |= WS_DISABLED;
        }
        was
    };
    if was_disabled == enable {
        send(ctx, hwnd, WM_ENABLE, u32::from(enable), 0);
        if !enable {
            let focus_inside = {
                let u = user(ctx);
                u.subtree(hwnd).contains(&u.input.focus)
            };
            if focus_inside {
                input::set_focus(ctx, 0);
            }
        }
    }
    was_disabled
}

fn is_iconic(ctx: &mut Ctx, hwnd: u32) -> bool {
    user(ctx).window(hwnd).is_some_and(|w| w.style & WS_MINIMIZE != 0)
}

fn is_zoomed(ctx: &mut Ctx, hwnd: u32) -> bool {
    user(ctx).window(hwnd).is_some_and(|w| w.style & WS_MAXIMIZE != 0)
}

fn get_window_text(ctx: &mut Ctx, hwnd: u32, buf: u32, max: i32, unicode: bool) -> Result<u32, Fault> {
    if !window_exists(ctx, hwnd) {
        return Ok(ctx.fail(ERROR_INVALID_WINDOW_HANDLE, 0));
    }
    if max <= 0 {
        return Ok(0);
    }
    ctx.mem().write_bytes(buf, if unicode { &[0, 0] } else { &[0] })?;
    Ok(message::send_ex(ctx, hwnd, WM_GETTEXT, max as u32, buf, unicode))
}

fn get_window_text_a(ctx: &mut Ctx, hwnd: u32, buf: u32, max: i32) -> Result<u32, Fault> {
    get_window_text(ctx, hwnd, buf, max, false)
}

fn get_window_text_w(ctx: &mut Ctx, hwnd: u32, buf: u32, max: i32) -> Result<u32, Fault> {
    get_window_text(ctx, hwnd, buf, max, true)
}

fn get_window_text_length(ctx: &mut Ctx, hwnd: u32) -> u32 {
    if !window_exists(ctx, hwnd) {
        return ctx.fail(ERROR_INVALID_WINDOW_HANDLE, 0);
    }
    send(ctx, hwnd, WM_GETTEXTLENGTH, 0, 0)
}

fn set_window_text_a(ctx: &mut Ctx, hwnd: u32, text: u32) -> bool {
    if !window_exists(ctx, hwnd) {
        return ctx.fail(ERROR_INVALID_WINDOW_HANDLE, false);
    }
    message::send_ex(ctx, hwnd, WM_SETTEXT, 0, text, false) != 0
}

fn set_window_text_w(ctx: &mut Ctx, hwnd: u32, text: u32) -> bool {
    if !window_exists(ctx, hwnd) {
        return ctx.fail(ERROR_INVALID_WINDOW_HANDLE, false);
    }
    message::send_ex(ctx, hwnd, WM_SETTEXT, 0, text, true) != 0
}

fn prop_key(ctx: &Ctx, name: u32) -> Result<String, Fault> {
    if name < 0x1_0000 {
        let u = user(ctx);
        return Ok(u.atom_names.get(&(name as u16)).map_or_else(|| format!("#{name}"), |n| n.to_uppercase()));
    }
    Ok(Enc::A.read(ctx.mem(), name)?.to_uppercase())
}

fn get_prop_a(ctx: &mut Ctx, hwnd: u32, name: u32) -> Result<u32, Fault> {
    let key = prop_key(ctx, name)?;
    let u = user(ctx);
    Ok(u.window(hwnd).and_then(|w| w.props.iter().find(|(k, _)| *k == key)).map_or(0, |(_, v)| *v))
}

fn set_prop_a(ctx: &mut Ctx, hwnd: u32, name: u32, data: u32) -> Result<bool, Fault> {
    let key = prop_key(ctx, name)?;
    let mut u = user(ctx);
    let Some(w) = u.window_mut(hwnd) else { return Ok(false) };
    match w.props.iter_mut().find(|(k, _)| *k == key) {
        Some(slot) => slot.1 = data,
        None => w.props.push((key, data)),
    }
    Ok(true)
}

fn remove_prop_a(ctx: &mut Ctx, hwnd: u32, name: u32) -> Result<u32, Fault> {
    let key = prop_key(ctx, name)?;
    let mut u = user(ctx);
    let Some(w) = u.window_mut(hwnd) else { return Ok(0) };
    match w.props.iter().position(|(k, _)| *k == key) {
        Some(i) => Ok(w.props.remove(i).1),
        None => Ok(0),
    }
}

/// Calls `proc_(hwnd, lparam)` for each window until it returns FALSE.
fn enumerate(ctx: &mut Ctx, windows: Vec<u32>, proc_: u32, lparam: u32) -> bool {
    for hwnd in windows {
        if !window_exists(ctx, hwnd) {
            continue;
        }
        if ctx.call_guest(proc_, &[hwnd, lparam], CallConv::Stdcall) == 0 {
            return false;
        }
    }
    true
}

fn enum_child_windows(ctx: &mut Ctx, parent: u32, proc_: u32, lparam: u32) -> bool {
    let list = {
        let u = user(ctx);
        let root = if parent == 0 { u.desktop } else { parent };
        let mut list = Vec::new();
        fn walk(u: &UserState, h: u32, out: &mut Vec<u32>) {
            if let Some(w) = u.window(h) {
                for &c in &w.children {
                    out.push(c);
                    walk(u, c, out);
                }
            }
        }
        walk(&u, root, &mut list);
        list
    };
    enumerate(ctx, list, proc_, lparam);
    true
}

fn enum_windows(ctx: &mut Ctx, proc_: u32, lparam: u32) -> bool {
    let list = {
        let u = user(ctx);
        u.window(u.desktop).map(|d| d.children.clone()).unwrap_or_default()
    };
    enumerate(ctx, list, proc_, lparam)
}

fn enum_thread_windows(ctx: &mut Ctx, thread: u32, proc_: u32, lparam: u32) -> bool {
    let list = {
        let u = user(ctx);
        u.window(u.desktop)
            .map(|d| d.children.iter().copied().filter(|h| u.window(*h).is_some_and(|w| w.thread == thread)).collect())
            .unwrap_or_default()
    };
    enumerate(ctx, list, proc_, lparam)
}

fn find_window_ex(ctx: &mut Ctx, parent: u32, after: u32, class: u32, title: u32) -> Result<u32, Fault> {
    let class = if class == 0 { None } else { Some(ClassName::read(ctx.mem(), class, Enc::A)?) };
    let title = if title == 0 { None } else { Some(Enc::A.read(ctx.mem(), title)?) };
    let u = user(ctx);
    let root = if parent == 0 { u.desktop } else { parent };
    let Some(p) = u.window(root) else { return Ok(0) };
    let start = if after == 0 { 0 } else { p.children.iter().position(|&c| c == after).map_or(p.children.len(), |i| i + 1) };
    for &h in &p.children[start..] {
        let Some(w) = u.window(h) else { continue };
        let class_ok = match &class {
            None => true,
            Some(ClassName::Atom(a)) => w.class_atom == *a,
            Some(ClassName::Name(n)) => u.class_by_atom(w.class_atom).is_some_and(|c| c.name.eq_ignore_ascii_case(n)),
        };
        let title_ok = title.as_ref().is_none_or(|t| w.text.eq_ignore_ascii_case(t));
        if class_ok && title_ok {
            return Ok(h);
        }
    }
    Ok(0)
}

fn find_window_a(ctx: &mut Ctx, class: u32, title: u32) -> Result<u32, Fault> {
    find_window_ex(ctx, 0, 0, class, title)
}

fn find_window_ex_a(ctx: &mut Ctx, parent: u32, after: u32, class: u32, title: u32) -> Result<u32, Fault> {
    find_window_ex(ctx, parent, after, class, title)
}

fn get_window_thread_process_id(ctx: &mut Ctx, hwnd: u32, pid: u32) -> Result<u32, Fault> {
    let thread = user(ctx).window(hwnd).map(|w| w.thread);
    let Some(thread) = thread else { return Ok(ctx.fail(ERROR_INVALID_WINDOW_HANDLE, 0)) };
    if pid != 0 {
        let process_id = super::super::guest_call::call_import(ctx.cpu, "kernel32", "GetCurrentProcessId", &[]);
        put_u32(ctx.mem(), pid, process_id)?;
    }
    Ok(if thread == 0 { ctx.thread_id() } else { thread })
}

/// The deepest visible window containing a screen point.
pub fn window_at(u: &UserState, x: i32, y: i32) -> u32 {
    let mut h = u.desktop;
    loop {
        let Some(w) = u.window(h) else { return 0 };
        let next = w.children.iter().copied().find(|&c| {
            u.window(c).is_some_and(|cw| cw.visible() && cw.style & WS_DISABLED == 0) && u.screen_rect(c).contains(x, y)
        });
        match next {
            Some(c) => h = c,
            None => return if h == u.desktop { 0 } else { h },
        }
    }
}

fn window_from_point(ctx: &mut Ctx, x: i32, y: i32) -> u32 {
    let u = user(ctx);
    let h = window_at(&u, x, y);
    if h == 0 { u.desktop } else { h }
}

fn child_window_from_point(ctx: &mut Ctx, parent: u32, x: i32, y: i32) -> u32 {
    let u = user(ctx);
    let Some(p) = u.window(parent) else { return 0 };
    let (ox, oy) = u.client_origin(parent);
    let (sx, sy) = (x + ox, y + oy);
    if !u.screen_rect(parent).contains(sx, sy) && parent != u.desktop {
        return 0;
    }
    p.children.iter().copied().find(|&c| u.screen_rect(c).contains(sx, sy)).unwrap_or(parent)
}
