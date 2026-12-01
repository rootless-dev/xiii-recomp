//! `DefWindowProc` and `CallWindowProc`.

use super::super::abi::{Ctx, stdcall};
use super::super::guest_call::CallConv;
use super::super::kernel32::Enc;
use super::super::table::HostTable;
use super::message::{post, send};
use super::window::{default_client, destroy_window, show_window, sync_host};
use super::*;
use crate::host::keymap;
use crate::mem::Fault;

pub fn register(t: &mut HostTable) {
    let u = "user32";
    t.add(u, "DefWindowProcA", stdcall!(def_window_proc_a));
    t.add(u, "DefWindowProcW", stdcall!(def_window_proc_w));
    t.add(u, "DefMDIChildProcA", stdcall!(def_window_proc_a));
    t.add(u, "DefMDIChildProcW", stdcall!(def_window_proc_w));
    t.add(u, "CallWindowProcA", stdcall!(call_window_proc));
    t.add(u, "CallWindowProcW", stdcall!(call_window_proc));
}

fn def_window_proc_a(ctx: &mut Ctx, hwnd: u32, msg: u32, wparam: u32, lparam: u32) -> u32 {
    def_window_proc(ctx, hwnd, msg, wparam, lparam, false)
}

fn def_window_proc_w(ctx: &mut Ctx, hwnd: u32, msg: u32, wparam: u32, lparam: u32) -> u32 {
    def_window_proc(ctx, hwnd, msg, wparam, lparam, true)
}

fn call_window_proc(ctx: &mut Ctx, proc_: u32, hwnd: u32, msg: u32, wparam: u32, lparam: u32) -> u32 {
    if proc_ == 0 {
        return 0;
    }
    ctx.call_guest(proc_, &[hwnd, msg, wparam, lparam], CallConv::Stdcall)
}

fn enc(unicode: bool) -> Enc {
    if unicode { Enc::W } else { Enc::A }
}

/// Sets the window text (`WM_SETTEXT` and `WM_NCCREATE`).
pub fn set_text(ctx: &mut Ctx, hwnd: u32, text: u32, unicode: bool) -> Result<(), Fault> {
    let s = if text == 0 { String::new() } else { enc(unicode).read(ctx.mem(), text)? };
    let top_level = {
        let mut u = user(ctx);
        let desktop = u.desktop;
        let Some(w) = u.window_mut(hwnd) else { return Ok(()) };
        w.text = s;
        w.parent == desktop
    };
    if top_level {
        sync_host(ctx, hwnd);
    }
    Ok(())
}

/// Copies the window text into a `max`-character buffer.
pub fn get_text(ctx: &mut Ctx, hwnd: u32, max: u32, buf: u32, unicode: bool) -> Result<u32, Fault> {
    let text = user(ctx).window(hwnd).map(|w| w.text.clone()).unwrap_or_default();
    misc::copy_truncated(ctx.mem(), enc(unicode), buf, max, &text)
}

/// Brush handle for a class background (`COLOR_* + 1` values included).
pub fn class_background(ctx: &Ctx, hwnd: u32) -> u32 {
    let u = user(ctx);
    u.window(hwnd).and_then(|w| u.class_by_atom(w.class_atom)).map_or(0, |c| c.background)
}

pub fn def_window_proc(ctx: &mut Ctx, hwnd: u32, msg: u32, wparam: u32, lparam: u32, unicode: bool) -> u32 {
    def_window_proc_inner(ctx, hwnd, msg, wparam, lparam, unicode).unwrap_or_else(|fault| {
        super::super::trap::fatal(format_args!("DefWindowProc({msg:#x}): {fault}"))
    })
}

fn def_window_proc_inner(ctx: &mut Ctx, hwnd: u32, msg: u32, wparam: u32, lparam: u32, unicode: bool) -> Result<u32, Fault> {
    let Some((style, ex_style, menu, is_child, parent)) =
        user(ctx).window(hwnd).map(|w| (w.style, w.ex_style, w.menu != 0 && !w.is_child(), w.is_child(), w.parent))
    else {
        return Ok(0);
    };
    Ok(match msg {
        WM_NCCREATE => {
            if lparam != 0 {
                let name = ctx.mem().read_u32(lparam + 36)?;
                if name >= 0x1_0000 {
                    set_text(ctx, hwnd, name, unicode)?;
                }
            }
            1
        }
        WM_NCCALCSIZE => {
            if lparam != 0 {
                let r = Rect::read(ctx.mem(), lparam)?;
                default_client(r, style, ex_style, menu).write(ctx.mem(), lparam)?;
            }
            0
        }
        WM_NCHITTEST => {
            let (x, y) = point_from_lparam(lparam);
            let u = user(ctx);
            if u.screen_client(hwnd).contains(x, y) {
                HTCLIENT
            } else if u.screen_rect(hwnd).contains(x, y) {
                HTCAPTION
            } else {
                HTNOWHERE
            }
        }
        WM_NCACTIVATE => 1,
        WM_CLOSE => {
            destroy_window(ctx, hwnd);
            0
        }
        WM_WINDOWPOSCHANGED => {
            let flags = ctx.mem().read_u32(lparam + 24)?;
            let client = user(ctx).window(hwnd).map(|w| w.client).unwrap_or_default();
            if flags & SWP_NOCLIENTMOVE == 0 {
                send(ctx, hwnd, WM_MOVE, 0, make_long(client.left, client.top));
            }
            if flags & SWP_NOCLIENTSIZE == 0 || flags & SWP_STATECHANGED != 0 {
                let style = user(ctx).window(hwnd).map_or(0, |w| w.style);
                let kind = if style & WS_MINIMIZE != 0 {
                    SIZE_MINIMIZED
                } else if style & WS_MAXIMIZE != 0 {
                    SIZE_MAXIMIZED
                } else {
                    SIZE_RESTORED
                };
                send(ctx, hwnd, WM_SIZE, kind, make_long(client.width(), client.height()));
            }
            0
        }
        WM_ACTIVATE => {
            if loword(wparam) != WA_INACTIVE && hiword(wparam) == 0 {
                input::set_focus(ctx, hwnd);
            }
            0
        }
        WM_MOUSEACTIVATE => {
            if is_child {
                let r = send(ctx, parent, WM_MOUSEACTIVATE, wparam, lparam);
                if r != 0 { r } else { MA_ACTIVATE }
            } else {
                MA_ACTIVATE
            }
        }
        WM_SETCURSOR => {
            if is_child && send(ctx, parent, WM_SETCURSOR, wparam, lparam) != 0 {
                return Ok(1);
            }
            if loword(lparam) == HTCLIENT {
                let cursor = {
                    let u = user(ctx);
                    u.window(hwnd).and_then(|w| u.class_by_atom(w.class_atom)).map_or(0, |c| c.cursor)
                };
                if cursor != 0 {
                    let mut u = user(ctx);
                    u.input.cursor_handle = cursor;
                    input::update_mouse_mode(&mut u);
                    return Ok(1);
                }
            }
            0
        }
        WM_ERASEBKGND => {
            let brush = class_background(ctx, hwnd);
            if brush == 0 {
                0
            } else {
                let (w, h) = user(ctx).window(hwnd).map(|w| w.client_size()).unwrap_or_default();
                super::super::gdi32::fill_rect(ctx, wparam, Rect::new(0, 0, w, h), brush);
                1
            }
        }
        WM_PAINT => {
            ctx.with_stack_bytes(64, |ctx, ps| {
                let hdc = paint::begin_paint(ctx, hwnd, ps)?;
                if hdc != 0 {
                    paint::end_paint(ctx, hwnd, ps)?;
                }
                Ok::<_, Fault>(())
            })?;
            0
        }
        WM_SETTEXT => {
            set_text(ctx, hwnd, lparam, unicode)?;
            1
        }
        WM_GETTEXT => get_text(ctx, hwnd, wparam, lparam, unicode)?,
        WM_GETTEXTLENGTH => {
            let text = user(ctx).window(hwnd).map(|w| w.text.clone()).unwrap_or_default();
            enc(unicode).len(&text)
        }
        WM_SYSCOMMAND => {
            match wparam & 0xFFF0 {
                SC_CLOSE => {
                    send(ctx, hwnd, WM_CLOSE, 0, 0);
                }
                SC_MINIMIZE => {
                    show_window(ctx, hwnd, SW_MINIMIZE);
                }
                SC_MAXIMIZE => {
                    show_window(ctx, hwnd, SW_MAXIMIZE_CMD);
                }
                SC_RESTORE => {
                    show_window(ctx, hwnd, SW_RESTORE);
                }
                _ => {}
            }
            0
        }
        WM_SYSKEYDOWN => {
            if wparam == u32::from(keymap::VK_F1 + 3) && lparam & (1 << 29) != 0 {
                let top = user(ctx).top_level(hwnd);
                post(ctx, top, WM_SYSCOMMAND, SC_CLOSE, 0);
            }
            0
        }
        WM_CTLCOLORMSGBOX..=WM_CTLCOLORSTATIC => {
            let edit_like = msg == WM_CTLCOLOREDIT || msg == WM_CTLCOLORLISTBOX;
            let (text, background) = if edit_like { (misc::COLOR_WINDOWTEXT, misc::COLOR_WINDOW) } else { (misc::COLOR_BTNTEXT, misc::COLOR_BTNFACE) };
            super::super::gdi32::set_dc_colors(ctx, wparam, misc::sys_color(text), misc::sys_color(background));
            super::super::gdi32::sys_color_brush(ctx, background)
        }
        WM_GETICON => user(ctx).window(hwnd).map_or(0, |w| w.icons[(wparam & 1) as usize]),
        WM_SETICON => {
            let mut u = user(ctx);
            u.window_mut(hwnd).map_or(0, |w| std::mem::replace(&mut w.icons[(wparam & 1) as usize], lparam))
        }
        WM_SETFONT => {
            if let Some(w) = user(ctx).window_mut(hwnd) {
                w.font = wparam;
            }
            0
        }
        WM_GETFONT => user(ctx).window(hwnd).map_or(0, |w| w.font),
        WM_QUERYENDSESSION => 1,
        WM_MOUSEWHEEL if is_child => send(ctx, parent, msg, wparam, lparam),
        _ => 0,
    })
}

/// `ShowWindow` command used by `SC_MAXIMIZE`.
const SW_MAXIMIZE_CMD: u32 = SW_SHOWMAXIMIZED;
