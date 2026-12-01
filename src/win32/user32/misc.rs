//! System metrics and colours, rectangle helpers, message boxes, the
//! clipboard, display settings and the USER drawing helpers.

use super::super::abi::{Ctx, stdcall};
use super::super::gdi32;
use super::super::kernel32::{Enc, write_u32s};
use super::super::table::HostTable;
use super::*;
use crate::host::{self, AlertStyle};
use crate::mem::Fault;

pub fn register(t: &mut HostTable) {
    let u = "user32";
    t.add(u, "GetSystemMetrics", stdcall!(get_system_metrics));
    t.add(u, "GetSysColor", stdcall!(get_sys_color));
    t.add(u, "GetSysColorBrush", stdcall!(get_sys_color_brush));
    t.add(u, "SystemParametersInfoA", stdcall!(system_parameters_info));
    t.add(u, "CopyRect", stdcall!(copy_rect));
    t.add(u, "SetRect", stdcall!(set_rect));
    t.add(u, "SetRectEmpty", stdcall!(set_rect_empty));
    t.add(u, "OffsetRect", stdcall!(offset_rect));
    t.add(u, "InflateRect", stdcall!(inflate_rect));
    t.add(u, "IntersectRect", stdcall!(intersect_rect));
    t.add(u, "UnionRect", stdcall!(union_rect));
    t.add(u, "IsRectEmpty", stdcall!(is_rect_empty));
    t.add(u, "PtInRect", stdcall!(pt_in_rect));
    t.add(u, "EqualRect", stdcall!(equal_rect));
    t.add(u, "MessageBoxA", stdcall!(message_box_a));
    t.add(u, "MessageBoxW", stdcall!(message_box_w));
    t.add(u, "MessageBeep", stdcall!(message_beep));
    t.add(u, "GetLastActivePopup", stdcall!(get_last_active_popup));
    t.add(u, "GetProcessWindowStation", stdcall!(get_process_window_station));
    t.add(u, "GetUserObjectInformationA", stdcall!(get_user_object_information_a));
    t.add(u, "ExitWindowsEx", stdcall!(exit_windows_ex));
    t.add(u, "OpenClipboard", stdcall!(open_clipboard));
    t.add(u, "CloseClipboard", stdcall!(close_clipboard));
    t.add(u, "EmptyClipboard", stdcall!(empty_clipboard));
    t.add(u, "SetClipboardData", stdcall!(set_clipboard_data));
    t.add(u, "GetClipboardData", stdcall!(get_clipboard_data));
    t.add(u, "IsClipboardFormatAvailable", stdcall!(is_clipboard_format_available));
    t.add(u, "EnumDisplaySettingsA", stdcall!(enum_display_settings_a));
    t.add(u, "EnumDisplaySettingsW", stdcall!(enum_display_settings_w));
    t.add(u, "ChangeDisplaySettingsA", stdcall!(change_display_settings_a));
    t.add(u, "ChangeDisplaySettingsW", stdcall!(change_display_settings_w));
    t.add(u, "FillRect", stdcall!(fill_rect));
    t.add(u, "FrameRect", stdcall!(frame_rect));
    t.add(u, "DrawEdge", stdcall!(draw_edge));
    t.add(u, "DrawFocusRect", stdcall!(draw_focus_rect));
    t.add(u, "DrawTextA", stdcall!(draw_text_a));
    t.add(u, "DrawTextExA", stdcall!(draw_text_ex_a));
}

pub const SM_CYCAPTION_VALUE: i32 = 19;
pub const SM_CYSMCAPTION_VALUE: i32 = 15;
pub const SM_CYMENU_VALUE: i32 = 19;
pub const SM_CXMINTRACK_VALUE: i32 = 112;
pub const SM_CYMINTRACK_VALUE: i32 = 27;

/// Handle of the standard arrow cursor.
pub const SYSTEM_CURSOR_ARROW: u32 = SYSTEM_IMAGE_BASE | 32512;
/// System icons and cursors have fixed handles: this base plus their id.
pub const SYSTEM_IMAGE_BASE: u32 = 0x00FF_0000;

/// The `pixels`-long copy convention of `GetWindowText` and friends:
/// copies at most `size - 1` characters plus a terminator and returns the
/// number copied.
pub fn copy_truncated(mem: &GuestMemory, enc: Enc, buf: u32, size: u32, s: &str) -> Result<u32, Fault> {
    if size == 0 || buf == 0 {
        return Ok(0);
    }
    let units = enc.encode(s);
    let max = ((size - 1) * enc.unit()) as usize;
    let mut out = units[..units.len().min(max)].to_vec();
    if enc == Enc::W && out.len() % 2 == 1 {
        out.pop();
    }
    let len = out.len() as u32 / enc.unit();
    out.extend(std::iter::repeat_n(0, enc.unit() as usize));
    mem.write_bytes(buf, &out)?;
    Ok(len)
}

fn get_system_metrics(ctx: &mut Ctx, index: i32) -> i32 {
    let (w, h) = {
        let u = user(ctx);
        (u.mode.width as i32, u.mode.height as i32)
    };
    match index {
        0 | 16 | 61 | 78 => w,
        1 | 62 | 79 => h,
        17 => h - SM_CYCAPTION_VALUE,
        2 | 3 | 20 | 21 => 16,
        4 => SM_CYCAPTION_VALUE,
        5 | 6 => 1,
        7 | 8 => 3,
        9 | 10 => 16,
        11 | 12 | 13 | 14 => 32,
        15 => SM_CYMENU_VALUE,
        19 => 1,
        22 | 23 => 0,
        28 => SM_CXMINTRACK_VALUE,
        29 => SM_CYMINTRACK_VALUE,
        30 | 31 => 18,
        32 | 33 => 4,
        34 => SM_CXMINTRACK_VALUE,
        35 => SM_CYMINTRACK_VALUE,
        36 | 37 => 4,
        38 | 39 => 75,
        43 => 3,
        45 | 46 => 2,
        49 | 50 => 16,
        51 => 12,
        52 => SM_CYSMCAPTION_VALUE,
        59 | 60 => w + 8,
        63 => 1,
        75 => 1,
        76 | 77 => 0,
        80 => 1,
        81 => 1,
        _ => 0,
    }
}

pub const COLOR_WINDOW: u32 = 5;
pub const COLOR_WINDOWTEXT: u32 = 8;
pub const COLOR_BTNFACE: u32 = 15;
pub const COLOR_BTNSHADOW: u32 = 16;
pub const COLOR_BTNTEXT: u32 = 18;
pub const COLOR_BTNHIGHLIGHT: u32 = 20;
pub const COLOR_3DDKSHADOW: u32 = 21;
pub const COLOR_3DLIGHT: u32 = 22;

const fn rgb(r: u32, g: u32, b: u32) -> u32 {
    r | (g << 8) | (b << 16)
}

/// Windows classic colours as `COLORREF`s.
const SYS_COLORS: [u32; 31] = [
    rgb(212, 208, 200),
    rgb(58, 110, 165),
    rgb(10, 36, 106),
    rgb(128, 128, 128),
    rgb(212, 208, 200),
    rgb(255, 255, 255),
    rgb(0, 0, 0),
    rgb(0, 0, 0),
    rgb(0, 0, 0),
    rgb(255, 255, 255),
    rgb(212, 208, 200),
    rgb(212, 208, 200),
    rgb(128, 128, 128),
    rgb(10, 36, 106),
    rgb(255, 255, 255),
    rgb(212, 208, 200),
    rgb(128, 128, 128),
    rgb(128, 128, 128),
    rgb(0, 0, 0),
    rgb(212, 208, 200),
    rgb(255, 255, 255),
    rgb(64, 64, 64),
    rgb(212, 208, 200),
    rgb(0, 0, 0),
    rgb(255, 255, 225),
    rgb(181, 181, 181),
    rgb(0, 0, 128),
    rgb(166, 202, 240),
    rgb(192, 192, 192),
    rgb(10, 36, 106),
    rgb(212, 208, 200),
];

pub fn sys_color(index: u32) -> u32 {
    SYS_COLORS.get(index as usize).copied().unwrap_or(0)
}

fn get_sys_color(_ctx: &mut Ctx, index: u32) -> u32 {
    sys_color(index)
}

fn get_sys_color_brush(ctx: &mut Ctx, index: u32) -> u32 {
    gdi32::sys_color_brush(ctx, index)
}

/// The active window when `hwnd` owns it (directly or through its owner
/// chain), otherwise `hwnd` itself.
fn get_last_active_popup(ctx: &mut Ctx, hwnd: u32) -> u32 {
    let u = user(ctx);
    if u.window(hwnd).is_none() {
        return 0;
    }
    let active = u.input.active;
    let mut owner = u.window(active).map_or(0, |w| w.owner);
    while owner != 0 {
        if owner == hwnd {
            return active;
        }
        owner = u.window(owner).map_or(0, |w| w.owner);
    }
    hwnd
}

/// The interactive window station: a pseudo-handle that only
/// `GetUserObjectInformation` understands.
const WINDOW_STATION: u32 = 0x0000_0E00;
const UOI_FLAGS: u32 = 1;
const WSF_VISIBLE: u32 = 1;
const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;

fn get_process_window_station(_ctx: &mut Ctx) -> u32 {
    WINDOW_STATION
}

/// `UOI_FLAGS` of the window station: visible, so that the C runtime shows
/// its message boxes as ordinary windows.
fn get_user_object_information_a(ctx: &mut Ctx, object: u32, index: u32, info: u32, length: u32, needed: u32) -> Result<bool, Fault> {
    if object != WINDOW_STATION || index != UOI_FLAGS {
        return Ok(ctx.fail(ERROR_INVALID_PARAMETER, false));
    }
    if needed != 0 {
        ctx.mem().write_u32(needed, 12)?;
    }
    if length < 12 || info == 0 {
        return Ok(ctx.fail(ERROR_INSUFFICIENT_BUFFER, false));
    }
    write_u32s(ctx.mem(), info, &[0, 0, WSF_VISIBLE])?;
    Ok(true)
}

const SPI_GETWORKAREA: u32 = 0x0030;
const SPI_GETSCREENSAVEACTIVE: u32 = 0x0010;

fn system_parameters_info(ctx: &mut Ctx, action: u32, _param: u32, out: u32, _winini: u32) -> Result<bool, Fault> {
    match action {
        SPI_GETWORKAREA => {
            let mode = user(ctx).mode;
            Rect::new(0, 0, mode.width as i32, mode.height as i32).write(ctx.mem(), out)?;
            Ok(true)
        }
        SPI_GETSCREENSAVEACTIVE => {
            ctx.mem().write_u32(out, 0)?;
            Ok(true)
        }
        _ => Ok(true),
    }
}

fn copy_rect(ctx: &mut Ctx, dst: u32, src: u32) -> Result<bool, Fault> {
    if dst == 0 || src == 0 {
        return Ok(false);
    }
    Rect::read(ctx.mem(), src)?.write(ctx.mem(), dst)?;
    Ok(true)
}

fn set_rect(ctx: &mut Ctx, rect: u32, left: i32, top: i32, right: i32, bottom: i32) -> Result<bool, Fault> {
    Rect::new(left, top, right, bottom).write(ctx.mem(), rect)?;
    Ok(true)
}

fn set_rect_empty(ctx: &mut Ctx, rect: u32) -> Result<bool, Fault> {
    Rect::default().write(ctx.mem(), rect)?;
    Ok(true)
}

fn offset_rect(ctx: &mut Ctx, rect: u32, dx: i32, dy: i32) -> Result<bool, Fault> {
    if rect == 0 {
        return Ok(false);
    }
    Rect::read(ctx.mem(), rect)?.offset(dx, dy).write(ctx.mem(), rect)?;
    Ok(true)
}

fn inflate_rect(ctx: &mut Ctx, rect: u32, dx: i32, dy: i32) -> Result<bool, Fault> {
    let r = Rect::read(ctx.mem(), rect)?;
    Rect::new(r.left - dx, r.top - dy, r.right + dx, r.bottom + dy).write(ctx.mem(), rect)?;
    Ok(true)
}

fn intersect_rect(ctx: &mut Ctx, dst: u32, a: u32, b: u32) -> Result<bool, Fault> {
    let r = Rect::read(ctx.mem(), a)?.intersect(&Rect::read(ctx.mem(), b)?);
    r.write(ctx.mem(), dst)?;
    Ok(!r.is_empty())
}

fn union_rect(ctx: &mut Ctx, dst: u32, a: u32, b: u32) -> Result<bool, Fault> {
    let r = Rect::read(ctx.mem(), a)?.union(&Rect::read(ctx.mem(), b)?);
    r.write(ctx.mem(), dst)?;
    Ok(!r.is_empty())
}

fn is_rect_empty(ctx: &mut Ctx, rect: u32) -> Result<bool, Fault> {
    Ok(rect == 0 || Rect::read(ctx.mem(), rect)?.is_empty())
}

fn pt_in_rect(ctx: &mut Ctx, rect: u32, x: i32, y: i32) -> Result<bool, Fault> {
    Ok(Rect::read(ctx.mem(), rect)?.contains(x, y))
}

fn equal_rect(ctx: &mut Ctx, a: u32, b: u32) -> Result<bool, Fault> {
    Ok(Rect::read(ctx.mem(), a)? == Rect::read(ctx.mem(), b)?)
}

/// Buttons of a `MessageBox` type, with their result codes.
fn message_box_buttons(kind: u32) -> Vec<(&'static str, u32)> {
    match kind & 0xF {
        1 => vec![("OK", IDOK), ("Cancel", IDCANCEL)],
        2 => vec![("Abort", IDABORT), ("Retry", IDRETRY), ("Ignore", IDIGNORE)],
        3 => vec![("Yes", IDYES), ("No", IDNO), ("Cancel", IDCANCEL)],
        4 => vec![("Yes", IDYES), ("No", IDNO)],
        5 => vec![("Retry", IDRETRY), ("Cancel", IDCANCEL)],
        6 => vec![("Cancel", IDCANCEL), ("Try Again", 10), ("Continue", 11)],
        _ => vec![("OK", IDOK)],
    }
}

/// Shows a message box: a native alert when the host backend runs, a
/// line on stderr in every case. Returns the button pressed (the default
/// button when nobody can answer).
pub fn message_box(ctx: &mut Ctx, text: &str, caption: &str, kind: u32) -> u32 {
    eprintln!("xiii-recomp: MessageBox [{caption}] {text}");
    let buttons = message_box_buttons(kind);
    let default = ((kind >> 8) & 0xF) as usize;
    let default = default.min(buttons.len() - 1);
    // The default button goes first: it answers Return on macOS.
    let mut order: Vec<usize> = vec![default];
    order.extend((0..buttons.len()).filter(|&i| i != default));
    let titles: Vec<&str> = order.iter().map(|&i| buttons[i].0).collect();
    let style = match kind & 0xF0 {
        0x10 => AlertStyle::Critical,
        0x30 => AlertStyle::Warning,
        _ => AlertStyle::Informational,
    };
    // Release mouse-look while the alert is up.
    let answer = host::message_box(text, caption, &titles, style);
    let _ = ctx;
    match answer {
        Some(i) => buttons[order[i.min(order.len() - 1)]].1,
        None => buttons[default].1,
    }
}

fn message_box_impl(ctx: &mut Ctx, _hwnd: u32, text: u32, caption: u32, kind: u32, enc: Enc) -> Result<u32, Fault> {
    let text = enc.read_opt(ctx.mem(), text)?.unwrap_or_default();
    let caption = enc.read_opt(ctx.mem(), caption)?.unwrap_or_else(|| "Error".to_string());
    Ok(message_box(ctx, &text, &caption, kind))
}

fn message_box_a(ctx: &mut Ctx, hwnd: u32, text: u32, caption: u32, kind: u32) -> Result<u32, Fault> {
    message_box_impl(ctx, hwnd, text, caption, kind, Enc::A)
}

fn message_box_w(ctx: &mut Ctx, hwnd: u32, text: u32, caption: u32, kind: u32) -> Result<u32, Fault> {
    message_box_impl(ctx, hwnd, text, caption, kind, Enc::W)
}

fn message_beep(_ctx: &mut Ctx, _kind: u32) -> bool {
    true
}

/// Logging off or shutting down the host is never done.
fn exit_windows_ex(ctx: &mut Ctx, flags: u32, _reason: u32) -> bool {
    eprintln!("xiii-recomp: ExitWindowsEx({flags:#x}) refused");
    ctx.fail(super::super::kernel32::ERROR_PRIVILEGE_NOT_HELD, false)
}

const CF_TEXT: u32 = 1;

fn open_clipboard(ctx: &mut Ctx, hwnd: u32) -> bool {
    let me = ctx.thread_id();
    let mut u = user(ctx);
    match u.clipboard.open {
        Some(owner) if owner != me => false,
        _ => {
            u.clipboard.open = Some(me);
            u.clipboard.owner = hwnd;
            true
        }
    }
}

fn close_clipboard(ctx: &mut Ctx) -> bool {
    let mut u = user(ctx);
    if u.clipboard.open.take().is_none() {
        drop(u);
        return ctx.fail(ERROR_CLIPBOARD_NOT_OPEN, false);
    }
    true
}

fn empty_clipboard(ctx: &mut Ctx) -> bool {
    let mut u = user(ctx);
    if u.clipboard.open.is_none() {
        drop(u);
        return ctx.fail(ERROR_CLIPBOARD_NOT_OPEN, false);
    }
    u.clipboard.data.clear();
    u.clipboard.published = None;
    true
}

fn set_clipboard_data(ctx: &mut Ctx, format: u32, data: u32) -> Result<u32, Fault> {
    if user(ctx).clipboard.open.is_none() {
        return Ok(ctx.fail(ERROR_CLIPBOARD_NOT_OPEN, 0));
    }
    if format == CF_TEXT && data != 0 {
        let text = Enc::A.read(ctx.mem(), data)?;
        host::set_clipboard_text(&text);
        user(ctx).clipboard.published = Some(text);
    }
    user(ctx).clipboard.data.insert(format, data);
    Ok(data)
}

/// Allocates a global memory block holding `text` in ANSI.
fn global_text(ctx: &mut Ctx, text: &str) -> Result<u32, Fault> {
    let bytes = super::super::text::string_to_ansi(text);
    let mem = ctx.mem();
    let addr = {
        let mut heaps = ctx.process.heaps.lock().unwrap();
        heaps.get_mut(ctx.process.process_heap).and_then(|h| h.alloc(mem, bytes.len() as u32 + 1, 0))
    };
    let Some(addr) = addr else { return Ok(0) };
    mem.write_cstr(addr, &bytes)?;
    Ok(addr)
}

fn get_clipboard_data(ctx: &mut Ctx, format: u32) -> Result<u32, Fault> {
    if user(ctx).clipboard.open.is_none() {
        return Ok(ctx.fail(ERROR_CLIPBOARD_NOT_OPEN, 0));
    }
    if format == CF_TEXT
        && let Some(text) = host::clipboard_text()
    {
        let changed = user(ctx).clipboard.published.as_deref() != Some(text.as_str());
        if changed {
            let block = global_text(ctx, &text)?;
            let mut u = user(ctx);
            u.clipboard.data.insert(CF_TEXT, block);
            u.clipboard.published = Some(text);
            return Ok(block);
        }
    }
    Ok(user(ctx).clipboard.data.get(&format).copied().unwrap_or(0))
}

fn is_clipboard_format_available(ctx: &mut Ctx, format: u32) -> bool {
    if format == CF_TEXT && host::clipboard_text().is_some() {
        return true;
    }
    user(ctx).clipboard.data.contains_key(&format)
}

const DM_BITSPERPEL: u32 = 0x0004_0000;
const DM_PELSWIDTH: u32 = 0x0008_0000;
const DM_PELSHEIGHT: u32 = 0x0010_0000;
const DM_DISPLAYFLAGS: u32 = 0x0020_0000;
const DM_DISPLAYFREQUENCY: u32 = 0x0040_0000;
const DISP_CHANGE_SUCCESSFUL: i32 = 0;
const DISP_CHANGE_BADMODE: i32 = -2;
const CDS_TEST: u32 = 0x0002;
const WM_DISPLAYCHANGE: u32 = 0x007E;

/// Offsets of the `DEVMODE` fields used, for the A and W layouts.
struct DevModeLayout {
    size: u16,
    fields: u32,
    bits: u32,
}

fn layout(enc: Enc) -> DevModeLayout {
    match enc {
        Enc::A => DevModeLayout { size: 156, fields: 40, bits: 104 },
        Enc::W => DevModeLayout { size: 220, fields: 72, bits: 168 },
    }
}

fn enum_display_settings(ctx: &mut Ctx, _device: u32, index: u32, out: u32, enc: Enc) -> Result<bool, Fault> {
    let current = user(ctx).mode;
    let mode = match index {
        0xFFFF_FFFF => Some(current),
        0xFFFF_FFFE => Some(user(ctx).native_mode),
        i => host::display::modes().get(i as usize).copied(),
    };
    let Some(mode) = mode else { return Ok(false) };
    let l = layout(enc);
    let mem = ctx.mem();
    mem.fill(out, u32::from(l.size), 0)?;
    let name = "DISPLAY";
    enc.write(mem, out, name)?;
    mem.write_u16(out + l.fields - 8, 0x0401)?;
    mem.write_u16(out + l.fields - 4, l.size)?;
    mem.write_u32(out + l.fields, DM_BITSPERPEL | DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFLAGS | DM_DISPLAYFREQUENCY)?;
    write_u32s(mem, out + l.bits, &[mode.bits, mode.width, mode.height, 0, mode.refresh])?;
    Ok(true)
}

fn enum_display_settings_a(ctx: &mut Ctx, device: u32, index: u32, out: u32) -> Result<bool, Fault> {
    enum_display_settings(ctx, device, index, out, Enc::A)
}

fn enum_display_settings_w(ctx: &mut Ctx, device: u32, index: u32, out: u32) -> Result<bool, Fault> {
    enum_display_settings(ctx, device, index, out, Enc::W)
}

/// Every display mode `EnumDisplaySettings` lists, smallest first.
pub fn display_modes() -> Vec<host::display::DisplayMode> {
    host::display::modes()
}

/// The current display mode of the guest screen.
pub fn current_display_mode(ctx: &Ctx) -> host::display::DisplayMode {
    user(ctx).mode
}

/// Switches the guest screen to `mode` (the real display is untouched)
/// and tells the windows.
pub fn set_display_mode(ctx: &mut Ctx, mode: host::display::DisplayMode) {
    let tops = {
        let mut u = user(ctx);
        u.mode = mode;
        let desktop = u.desktop;
        if let Some(d) = u.window_mut(desktop) {
            d.rect = Rect::new(0, 0, mode.width as i32, mode.height as i32);
            d.client = d.rect;
        }
        let clip = u.input.clip;
        u.input.clip = clip.map(|c| c.intersect(&Rect::new(0, 0, mode.width as i32, mode.height as i32)));
        u.window(desktop).map(|d| d.children.clone()).unwrap_or_default()
    };
    host::display::set_guest_screen(mode.width, mode.height);
    super::window::sync_all_hosts(ctx);
    for h in tops {
        super::message::send(ctx, h, WM_DISPLAYCHANGE, mode.bits, make_long(mode.width as i32, mode.height as i32));
    }
}

fn change_display_settings(ctx: &mut Ctx, devmode: u32, flags: u32, enc: Enc) -> Result<i32, Fault> {
    let (current, native) = {
        let u = user(ctx);
        (u.mode, u.native_mode)
    };
    let target = if devmode == 0 {
        native
    } else {
        let l = layout(enc);
        let mem = ctx.mem();
        let fields = mem.read_u32(devmode + l.fields)?;
        let get = |bit: u32, off: u32, default: u32| -> Result<u32, Fault> {
            if fields & bit != 0 { mem.read_u32(devmode + l.bits + off) } else { Ok(default) }
        };
        host::display::DisplayMode {
            bits: get(DM_BITSPERPEL, 0, current.bits)?,
            width: get(DM_PELSWIDTH, 4, current.width)?,
            height: get(DM_PELSHEIGHT, 8, current.height)?,
            refresh: native.refresh,
        }
    };
    let valid = host::display::modes().iter().any(|m| m.width == target.width && m.height == target.height && m.bits == target.bits);
    if !valid {
        return Ok(DISP_CHANGE_BADMODE);
    }
    if flags & CDS_TEST == 0 && target != current {
        set_display_mode(ctx, target);
    }
    Ok(DISP_CHANGE_SUCCESSFUL)
}

fn change_display_settings_a(ctx: &mut Ctx, devmode: u32, flags: u32) -> Result<i32, Fault> {
    change_display_settings(ctx, devmode, flags, Enc::A)
}

fn change_display_settings_w(ctx: &mut Ctx, devmode: u32, flags: u32) -> Result<i32, Fault> {
    change_display_settings(ctx, devmode, flags, Enc::W)
}

/// A brush argument: `COLOR_* + 1` values select the system colour brush.
fn brush_arg(ctx: &mut Ctx, brush: u32) -> u32 {
    if brush != 0 && brush <= 31 { gdi32::sys_color_brush(ctx, brush - 1) } else { brush }
}

fn fill_rect(ctx: &mut Ctx, hdc: u32, rect: u32, brush: u32) -> Result<i32, Fault> {
    let r = Rect::read(ctx.mem(), rect)?;
    let brush = brush_arg(ctx, brush);
    Ok(i32::from(gdi32::fill_rect(ctx, hdc, r, brush)))
}

fn frame_rect(ctx: &mut Ctx, hdc: u32, rect: u32, brush: u32) -> Result<i32, Fault> {
    let r = Rect::read(ctx.mem(), rect)?;
    let brush = brush_arg(ctx, brush);
    for edge in [
        Rect::new(r.left, r.top, r.right, r.top + 1),
        Rect::new(r.left, r.bottom - 1, r.right, r.bottom),
        Rect::new(r.left, r.top, r.left + 1, r.bottom),
        Rect::new(r.right - 1, r.top, r.right, r.bottom),
    ] {
        gdi32::fill_rect(ctx, hdc, edge, brush);
    }
    Ok(1)
}

const BDR_RAISEDOUTER: u32 = 0x0001;
const BDR_SUNKENOUTER: u32 = 0x0002;
const BDR_RAISEDINNER: u32 = 0x0004;
const BDR_SUNKENINNER: u32 = 0x0008;
const BF_LEFT: u32 = 0x0001;
const BF_TOP: u32 = 0x0002;
const BF_RIGHT: u32 = 0x0004;
const BF_BOTTOM: u32 = 0x0008;
const BF_MIDDLE: u32 = 0x0800;
const BF_ADJUST: u32 = 0x2000;

/// Draws one 1-pixel ring of a 3D edge.
fn edge_ring(ctx: &mut Ctx, hdc: u32, r: Rect, flags: u32, top_left: u32, bottom_right: u32) {
    let tl = gdi32::sys_color_brush(ctx, top_left);
    let br = gdi32::sys_color_brush(ctx, bottom_right);
    if flags & BF_TOP != 0 {
        gdi32::fill_rect(ctx, hdc, Rect::new(r.left, r.top, r.right, r.top + 1), tl);
    }
    if flags & BF_LEFT != 0 {
        gdi32::fill_rect(ctx, hdc, Rect::new(r.left, r.top, r.left + 1, r.bottom), tl);
    }
    if flags & BF_BOTTOM != 0 {
        gdi32::fill_rect(ctx, hdc, Rect::new(r.left, r.bottom - 1, r.right, r.bottom), br);
    }
    if flags & BF_RIGHT != 0 {
        gdi32::fill_rect(ctx, hdc, Rect::new(r.right - 1, r.top, r.right, r.bottom), br);
    }
}

fn draw_edge(ctx: &mut Ctx, hdc: u32, rect: u32, edge: u32, flags: u32) -> Result<bool, Fault> {
    let mut r = Rect::read(ctx.mem(), rect)?;
    if edge & (BDR_RAISEDOUTER | BDR_SUNKENOUTER) != 0 {
        let (a, b) = if edge & BDR_RAISEDOUTER != 0 { (COLOR_3DLIGHT, COLOR_3DDKSHADOW) } else { (COLOR_BTNSHADOW, COLOR_BTNHIGHLIGHT) };
        edge_ring(ctx, hdc, r, flags, a, b);
        r = Rect::new(r.left + 1, r.top + 1, r.right - 1, r.bottom - 1);
    }
    if edge & (BDR_RAISEDINNER | BDR_SUNKENINNER) != 0 {
        let (a, b) = if edge & BDR_RAISEDINNER != 0 { (COLOR_BTNHIGHLIGHT, COLOR_BTNSHADOW) } else { (COLOR_3DDKSHADOW, COLOR_3DLIGHT) };
        edge_ring(ctx, hdc, r, flags, a, b);
        r = Rect::new(r.left + 1, r.top + 1, r.right - 1, r.bottom - 1);
    }
    if flags & BF_MIDDLE != 0 {
        let face = gdi32::sys_color_brush(ctx, COLOR_BTNFACE);
        gdi32::fill_rect(ctx, hdc, r, face);
    }
    if flags & BF_ADJUST != 0 {
        r.write(ctx.mem(), rect)?;
    }
    Ok(true)
}

fn draw_focus_rect(ctx: &mut Ctx, hdc: u32, rect: u32) -> Result<bool, Fault> {
    let r = Rect::read(ctx.mem(), rect)?;
    gdi32::invert_frame(ctx, hdc, r);
    Ok(true)
}

const DT_CENTER: u32 = 0x0001;
const DT_RIGHT: u32 = 0x0002;
const DT_VCENTER: u32 = 0x0004;
const DT_BOTTOM: u32 = 0x0008;
const DT_SINGLELINE: u32 = 0x0020;
const DT_CALCRECT: u32 = 0x0400;

fn draw_text(ctx: &mut Ctx, hdc: u32, text: u32, count: i32, rect: u32, format: u32) -> Result<i32, Fault> {
    let s = if count < 0 {
        Enc::A.read(ctx.mem(), text)?
    } else {
        super::super::text::ansi_to_string(&ctx.mem().read_bytes(text, count as u32)?)
    };
    let lines: Vec<&str> = if format & DT_SINGLELINE != 0 { vec![s.as_str()] } else { s.split('\n').collect() };
    let mut r = Rect::read(ctx.mem(), rect)?;
    let line_h = gdi32::text_extent(ctx, hdc, "X").1;
    let width = lines.iter().map(|l| gdi32::text_extent(ctx, hdc, l.trim_end_matches('\r')).0).max().unwrap_or(0);
    let height = line_h * lines.len() as i32;
    if format & DT_CALCRECT != 0 {
        r.right = r.left + width;
        r.bottom = r.top + height;
        r.write(ctx.mem(), rect)?;
        return Ok(height);
    }
    let mut y = r.top;
    if format & DT_SINGLELINE != 0 {
        if format & DT_VCENTER != 0 {
            y = r.top + (r.height() - height) / 2;
        } else if format & DT_BOTTOM != 0 {
            y = r.bottom - height;
        }
    }
    for line in lines {
        let line = line.trim_end_matches('\r');
        let w = gdi32::text_extent(ctx, hdc, line).0;
        let x = if format & DT_CENTER != 0 {
            r.left + (r.width() - w) / 2
        } else if format & DT_RIGHT != 0 {
            r.right - w
        } else {
            r.left
        };
        gdi32::text_out(ctx, hdc, x, y, line);
        y += line_h;
    }
    Ok(height)
}

fn draw_text_a(ctx: &mut Ctx, hdc: u32, text: u32, count: i32, rect: u32, format: u32) -> Result<i32, Fault> {
    draw_text(ctx, hdc, text, count, rect, format)
}

fn draw_text_ex_a(ctx: &mut Ctx, hdc: u32, text: u32, count: i32, rect: u32, format: u32, _params: u32) -> Result<i32, Fault> {
    draw_text(ctx, hdc, text, count, rect, format)
}
