//! Dialogs: templates, creation with `WM_INITDIALOG`, `DefDlgProc`,
//! modal loops and the dialog item helpers.
//!
//! Dialogs are real windows with real controls (as bookkeeping), but no
//! native widgets are shown, so nobody can click a button. A modal dialog
//! that is still waiting once its message queue has gone idle is
//! answered like a user pressing Return (its default push button, or
//! `IDOK`), then Escape (`IDCANCEL`); each answer is reported on stderr.

use std::time::Duration;

use super::super::abi::{Ctx, stdcall};
use super::super::guest_call::CallConv;
use super::super::kernel32::{Enc, put_u32};
use super::super::table::HostTable;
use super::class::ClassName;
use super::defproc::def_window_proc;
use super::message::{dispatch, peek, post, send, send_ex, wait_for_input};
use super::paint::update_window;
use super::resources::{RT_DIALOG, ResName, find_resource, load_bitmap_resource};
use super::window::{CreateParams, create_window, destroy_window, extra_u32, nc_insets, set_extra_u32, show_window, window_exists};
use super::*;
use crate::host::keymap;
use crate::mem::Fault;

pub fn register(t: &mut HostTable) {
    let u = "user32";
    t.add(u, "DefDlgProcA", stdcall!(def_dlg_proc_a));
    t.add(u, "DefDlgProcW", stdcall!(def_dlg_proc_w));
    t.add(u, "CreateDialogParamA", stdcall!(create_dialog_param_a));
    t.add(u, "CreateDialogParamW", stdcall!(create_dialog_param_w));
    t.add(u, "CreateDialogIndirectParamA", stdcall!(create_dialog_indirect_param));
    t.add(u, "DialogBoxParamA", stdcall!(dialog_box_param_a));
    t.add(u, "DialogBoxParamW", stdcall!(dialog_box_param_w));
    t.add(u, "DialogBoxIndirectParamA", stdcall!(dialog_box_indirect_param));
    t.add(u, "EndDialog", stdcall!(end_dialog));
    t.add(u, "GetDlgItem", stdcall!(get_dlg_item_import));
    t.add(u, "GetDlgCtrlID", stdcall!(get_dlg_ctrl_id));
    t.add(u, "SetDlgItemTextA", stdcall!(set_dlg_item_text_a));
    t.add(u, "GetDlgItemTextA", stdcall!(get_dlg_item_text_a));
    t.add(u, "SetDlgItemInt", stdcall!(set_dlg_item_int));
    t.add(u, "GetDlgItemInt", stdcall!(get_dlg_item_int));
    t.add(u, "SendDlgItemMessageA", stdcall!(send_dlg_item_message_a));
    t.add(u, "CheckDlgButton", stdcall!(check_dlg_button));
    t.add(u, "IsDlgButtonChecked", stdcall!(is_dlg_button_checked));
    t.add(u, "MapDialogRect", stdcall!(map_dialog_rect));
    t.add(u, "GetDialogBaseUnits", stdcall!(get_dialog_base_units));
    t.add(u, "IsDialogMessageA", stdcall!(is_dialog_message));
}

const DS_SETFONT: u32 = 0x40;
const DS_CENTER: u32 = 0x0800;
const DS_SHELLFONT: u32 = 0x48;
const BS_DEFPUSHBUTTON: u32 = 1;
const SS_ICON: u32 = 3;
const SS_BITMAP: u32 = 0x0E;
const STM_SETIMAGE: u32 = 0x0172;
const BM_GETCHECK: u32 = 0x00F0;
const BM_SETCHECK: u32 = 0x00F1;

/// Dialog base units (MS Sans Serif 8).
const BASE_X: i32 = 6;
const BASE_Y: i32 = 13;

fn dlu_x(v: i32) -> i32 {
    v * BASE_X / 4
}

fn dlu_y(v: i32) -> i32 {
    v * BASE_Y / 8
}

/// A `sz_Or_Ord` field.
#[derive(Clone, Debug, PartialEq, Eq)]
enum SzOrOrd {
    None,
    Ord(u16),
    Str(String),
}

fn read_sz_or_ord(mem: &GuestMemory, at: &mut u32) -> Result<SzOrOrd, Fault> {
    let first = mem.read_u16(*at)?;
    match first {
        0 => {
            *at += 2;
            Ok(SzOrOrd::None)
        }
        0xFFFF => {
            let ord = mem.read_u16(*at + 2)?;
            *at += 4;
            Ok(SzOrOrd::Ord(ord))
        }
        _ => {
            let units = mem.read_wstr(*at)?;
            *at += 2 * (units.len() as u32 + 1);
            Ok(SzOrOrd::Str(String::from_utf16_lossy(&units)))
        }
    }
}

fn read_i16(mem: &GuestMemory, at: u32) -> Result<i32, Fault> {
    Ok(i32::from(mem.read_u16(at)? as i16))
}

#[derive(Debug)]
struct ItemTemplate {
    style: u32,
    ex_style: u32,
    rect: (i32, i32, i32, i32),
    id: u32,
    class: SzOrOrd,
    title: SzOrOrd,
    data: u32,
}

#[derive(Debug)]
struct DialogTemplate {
    style: u32,
    ex_style: u32,
    rect: (i32, i32, i32, i32),
    menu: SzOrOrd,
    class: SzOrOrd,
    title: String,
    items: Vec<ItemTemplate>,
}

fn parse_template(mem: &GuestMemory, addr: u32) -> Result<DialogTemplate, Fault> {
    let extended = mem.read_u16(addr)? == 1 && mem.read_u16(addr + 2)? == 0xFFFF;
    let (style, ex_style, count, mut at) = if extended {
        (mem.read_u32(addr + 12)?, mem.read_u32(addr + 8)?, mem.read_u16(addr + 16)?, addr + 18)
    } else {
        (mem.read_u32(addr)?, mem.read_u32(addr + 4)?, mem.read_u16(addr + 8)?, addr + 10)
    };
    let rect = (read_i16(mem, at)?, read_i16(mem, at + 2)?, read_i16(mem, at + 4)?, read_i16(mem, at + 6)?);
    at += 8;
    let menu = read_sz_or_ord(mem, &mut at)?;
    let class = read_sz_or_ord(mem, &mut at)?;
    let title = match read_sz_or_ord(mem, &mut at)? {
        SzOrOrd::Str(s) => s,
        _ => String::new(),
    };
    if style & DS_SETFONT != 0 || style & DS_SHELLFONT == DS_SHELLFONT {
        at += if extended { 6 } else { 2 };
        let face = mem.read_wstr(at)?;
        at += 2 * (face.len() as u32 + 1);
    }
    let mut items = Vec::new();
    for _ in 0..count {
        at = (at + 3) & !3;
        let (style, ex_style, rect_at, id, next) = if extended {
            (mem.read_u32(at + 8)?, mem.read_u32(at + 4)?, at + 12, mem.read_u32(at + 20)?, at + 24)
        } else {
            (mem.read_u32(at)?, mem.read_u32(at + 4)?, at + 8, u32::from(mem.read_u16(at + 16)?), at + 18)
        };
        let rect = (
            read_i16(mem, rect_at)?,
            read_i16(mem, rect_at + 2)?,
            read_i16(mem, rect_at + 4)?,
            read_i16(mem, rect_at + 6)?,
        );
        at = next;
        let class = read_sz_or_ord(mem, &mut at)?;
        let title = read_sz_or_ord(mem, &mut at)?;
        let extra = u32::from(mem.read_u16(at)?);
        let data = if extra > 0 { at + 2 } else { 0 };
        at += 2 + extra;
        items.push(ItemTemplate { style, ex_style, rect, id, class, title, data });
    }
    Ok(DialogTemplate { style, ex_style, rect, menu, class, title, items })
}

fn class_name(s: &SzOrOrd, default: u16) -> ClassName {
    match s {
        SzOrOrd::None => ClassName::Atom(default),
        SzOrOrd::Ord(o) => ClassName::Atom(*o),
        SzOrOrd::Str(s) => ClassName::Name(s.clone()),
    }
}

/// Creates a dialog from the template at `template` (guest address).
fn create_dialog(ctx: &mut Ctx, instance: u32, template: u32, owner: u32, proc_: u32, param: u32, modal: bool) -> Result<u32, Fault> {
    let t = parse_template(ctx.mem(), template)?;
    let menu = match &t.menu {
        SzOrOrd::None => 0,
        other => {
            let name = match other {
                SzOrOrd::Ord(o) => u32::from(*o),
                _ => 0,
            };
            if name != 0 {
                super::super::guest_call::call_import(ctx.cpu, "user32", "LoadMenuA", &[instance, name])
            } else {
                0
            }
        }
    };
    let mut style = t.style;
    let visible = style & WS_VISIBLE != 0;
    style &= !WS_VISIBLE;
    let (x, y, cx, cy) = (dlu_x(t.rect.0), dlu_y(t.rect.1), dlu_x(t.rect.2), dlu_y(t.rect.3));
    let i = nc_insets(style, t.ex_style, menu != 0);
    let (width, height) = (cx + i.left + i.right, cy + i.top + i.bottom);
    let (mut wx, mut wy) = (x - i.left, y - i.top);
    let owner_top = if owner != 0 && window_exists(ctx, owner) { user(ctx).top_level(owner) } else { 0 };
    if style & DS_CENTER != 0 {
        let area = {
            let u = user(ctx);
            if owner_top != 0 {
                u.screen_rect(owner_top)
            } else {
                Rect::new(0, 0, u.mode.width as i32, u.mode.height as i32)
            }
        };
        wx = area.left + (area.width() - width) / 2;
        wy = area.top + (area.height() - height) / 2;
    } else if style & WS_CHILD == 0 && owner_top != 0 {
        let (ox, oy) = user(ctx).client_origin(owner_top);
        wx += ox;
        wy += oy;
    }
    let hwnd = create_window(
        ctx,
        CreateParams {
            ex_style: t.ex_style,
            class: class_name(&t.class, ATOM_DIALOG),
            name: t.title.clone(),
            style,
            x: wx,
            y: wy,
            width,
            height,
            parent: owner,
            menu,
            instance,
            param,
            name_ptr: 0,
            class_ptr: 0,
            enc: Enc::A,
        },
    )?;
    if hwnd == 0 {
        return Ok(0);
    }
    if let Some(w) = user(ctx).window_mut(hwnd) {
        if w.extra.len() < DLGWINDOWEXTRA as usize {
            w.extra.resize(DLGWINDOWEXTRA as usize, 0);
        }
        set_extra_u32(w, DWL_DLGPROC, proc_);
        w.dialog = Some(DialogState { modal, ..Default::default() });
        if !t.title.is_empty() {
            w.text = t.title.clone();
        }
    }
    let font = super::super::gdi32::stock_object(ctx, 17);
    let mut first_tab = 0;
    let mut def_id = 0;
    for item in &t.items {
        let class = class_name(&item.class, ATOM_STATIC);
        let title = match &item.title {
            SzOrOrd::Str(s) => s.clone(),
            SzOrOrd::Ord(o) => format!("#{o}"),
            SzOrOrd::None => String::new(),
        };
        let child = create_window(
            ctx,
            CreateParams {
                ex_style: item.ex_style | WS_EX_NOPARENTNOTIFY,
                class: class.clone(),
                name: title,
                style: item.style | WS_CHILD,
                x: dlu_x(item.rect.0),
                y: dlu_y(item.rect.1),
                width: dlu_x(item.rect.2),
                height: dlu_y(item.rect.3),
                parent: hwnd,
                menu: item.id,
                instance,
                param: item.data,
                name_ptr: 0,
                class_ptr: 0,
                enc: Enc::A,
            },
        )?;
        if child == 0 {
            continue;
        }
        send(ctx, child, WM_SETFONT, font, 0);
        if class == ClassName::Atom(ATOM_STATIC)
            && let SzOrOrd::Ord(o) = item.title
        {
            match item.style & 0x1F {
                SS_BITMAP => {
                    let bitmap = load_bitmap_resource(ctx, instance, &ResName::Id(u32::from(o)))?;
                    if bitmap != 0 {
                        send(ctx, child, STM_SETIMAGE, 0, bitmap);
                    }
                }
                SS_ICON => {
                    let icon = super::super::guest_call::call_import(ctx.cpu, "user32", "LoadIconA", &[instance, u32::from(o)]);
                    send(ctx, child, 0x0170, icon, 0);
                }
                _ => {}
            }
        }
        if class == ClassName::Atom(ATOM_BUTTON) && item.style & 0xF == BS_DEFPUSHBUTTON && def_id == 0 {
            def_id = item.id;
        }
        if first_tab == 0 && item.style & WS_TABSTOP != 0 && item.style & WS_DISABLED == 0 {
            first_tab = child;
        }
    }
    if let Some(d) = user(ctx).window_mut(hwnd).and_then(|w| w.dialog.as_mut()) {
        d.def_id = def_id;
    }
    send(ctx, hwnd, WM_SETFONT, font, 0);
    let focus = send(ctx, hwnd, WM_INITDIALOG, first_tab, param);
    if !window_exists(ctx, hwnd) {
        return Ok(0);
    }
    if focus != 0 && first_tab != 0 {
        input::set_focus(ctx, first_tab);
    }
    if visible || modal {
        let ended = user(ctx).window(hwnd).and_then(|w| w.dialog.as_ref()).is_some_and(|d| d.ended);
        if !ended {
            show_window(ctx, hwnd, SW_SHOWNORMAL);
            update_window(ctx, hwnd);
        }
    }
    Ok(hwnd)
}

fn template_address(ctx: &mut Ctx, instance: u32, name: u32, enc: Enc) -> Result<Option<u32>, Fault> {
    let res = ResName::read(ctx.mem(), name, enc)?;
    let found = find_resource(ctx, instance, RT_DIALOG, &res)?;
    if found.is_none() {
        eprintln!("xiii-recomp: dialog template {} not found", res.display());
    }
    Ok(found.map(|(addr, _)| addr))
}

fn create_dialog_param(ctx: &mut Ctx, instance: u32, name: u32, owner: u32, proc_: u32, param: u32, enc: Enc) -> Result<u32, Fault> {
    let Some(addr) = template_address(ctx, instance, name, enc)? else {
        return Ok(ctx.fail(ERROR_RESOURCE_NAME_NOT_FOUND, 0));
    };
    create_dialog(ctx, instance, addr, owner, proc_, param, false)
}

fn create_dialog_param_a(ctx: &mut Ctx, instance: u32, name: u32, owner: u32, proc_: u32, param: u32) -> Result<u32, Fault> {
    create_dialog_param(ctx, instance, name, owner, proc_, param, Enc::A)
}

fn create_dialog_param_w(ctx: &mut Ctx, instance: u32, name: u32, owner: u32, proc_: u32, param: u32) -> Result<u32, Fault> {
    create_dialog_param(ctx, instance, name, owner, proc_, param, Enc::W)
}

fn create_dialog_indirect_param(ctx: &mut Ctx, instance: u32, template: u32, owner: u32, proc_: u32, param: u32) -> Result<u32, Fault> {
    create_dialog(ctx, instance, template, owner, proc_, param, false)
}

fn dialog_state(ctx: &Ctx, hwnd: u32) -> Option<DialogState> {
    user(ctx).window(hwnd).and_then(|w| w.dialog.clone())
}

/// Simulates the user answering a dialog nobody can see.
fn auto_answer(ctx: &mut Ctx, hwnd: u32, attempt: u32) {
    let title = user(ctx).window(hwnd).map(|w| w.text.clone()).unwrap_or_default();
    match attempt {
        0 => {
            let def = send(ctx, hwnd, DM_GETDEFID, 0, 0);
            let id = if hiword(def) == DC_HASDEFID { loword(def) } else { IDOK };
            eprintln!("xiii-recomp: dialog \"{title}\" has no native UI; pressing its default button ({id})");
            let button = get_dlg_item(ctx, hwnd, id);
            send(ctx, hwnd, WM_COMMAND, make_long(id as i32, BN_CLICKED as i32), button);
        }
        1 => {
            eprintln!("xiii-recomp: dialog \"{title}\" still open; cancelling it");
            let button = get_dlg_item(ctx, hwnd, IDCANCEL);
            send(ctx, hwnd, WM_COMMAND, make_long(IDCANCEL as i32, BN_CLICKED as i32), button);
        }
        _ => {
            eprintln!("xiii-recomp: dialog \"{title}\" ignores cancel; closing it");
            if let Some(d) = user(ctx).window_mut(hwnd).and_then(|w| w.dialog.as_mut()) {
                d.ended = true;
                d.result = IDCANCEL;
            }
        }
    }
}

/// Handles the keyboard interface of a dialog: Return presses the
/// default button, Escape cancels. Returns whether the message was used.
fn dialog_key(ctx: &mut Ctx, hwnd: u32, m: &Msg) -> bool {
    if m.message != WM_KEYDOWN || !user(ctx).is_self_or_ancestor(hwnd, m.hwnd) {
        return false;
    }
    match m.wparam as u8 {
        keymap::VK_RETURN => {
            let def = send(ctx, hwnd, DM_GETDEFID, 0, 0);
            let id = if hiword(def) == DC_HASDEFID { loword(def) } else { IDOK };
            let button = get_dlg_item(ctx, hwnd, id);
            send(ctx, hwnd, WM_COMMAND, make_long(id as i32, BN_CLICKED as i32), button);
            true
        }
        keymap::VK_ESCAPE => {
            let button = get_dlg_item(ctx, hwnd, IDCANCEL);
            send(ctx, hwnd, WM_COMMAND, make_long(IDCANCEL as i32, BN_CLICKED as i32), button);
            true
        }
        _ => false,
    }
}

/// Runs a modal dialog until `EndDialog`; returns its result.
fn modal_loop(ctx: &mut Ctx, hwnd: u32, owner: u32) -> u32 {
    let owner_enabled = owner != 0 && user(ctx).window(owner).is_some_and(|w| w.style & WS_DISABLED == 0);
    if owner_enabled
        && let Some(w) = user(ctx).window_mut(owner)
    {
        w.style |= WS_DISABLED;
    }
    let mut attempts = 0;
    let mut idle_rounds = 0;
    let result = loop {
        match dialog_state(ctx, hwnd) {
            None => break u32::MAX,
            Some(d) if d.ended => break d.result,
            Some(_) => {}
        }
        if let Some(m) = peek(ctx, 0, 0, 0, true) {
            idle_rounds = 0;
            if m.message == WM_QUIT {
                let me = ctx.thread_id();
                user(ctx).queue(me).quit = Some(m.wparam);
                break 0;
            }
            if !dialog_key(ctx, hwnd, &m) {
                if m.message == WM_KEYDOWN || m.message == WM_SYSKEYDOWN {
                    let _ = ctx.with_stack_bytes(28, |ctx, at| {
                        let _ = m.write(ctx.mem(), at);
                        super::super::guest_call::call_import(ctx.cpu, "user32", "TranslateMessage", &[at]);
                    });
                }
                dispatch(ctx, &m, false);
            }
            continue;
        }
        idle_rounds += 1;
        if idle_rounds >= 3 {
            auto_answer(ctx, hwnd, attempts);
            attempts += 1;
            idle_rounds = 0;
            continue;
        }
        wait_for_input(ctx, Duration::from_millis(50));
    };
    if owner_enabled
        && let Some(w) = user(ctx).window_mut(owner)
    {
        w.style &= !WS_DISABLED;
    }
    if window_exists(ctx, hwnd) {
        destroy_window(ctx, hwnd);
    }
    if owner_enabled && window_exists(ctx, owner) {
        let top = user(ctx).top_level(owner);
        input::set_active(ctx, top, false);
    }
    result
}

fn dialog_box(ctx: &mut Ctx, instance: u32, template: u32, owner: u32, proc_: u32, param: u32) -> Result<i32, Fault> {
    let hwnd = create_dialog(ctx, instance, template, owner, proc_, param, true)?;
    if hwnd == 0 {
        return Ok(-1);
    }
    Ok(modal_loop(ctx, hwnd, owner) as i32)
}

fn dialog_box_param_a(ctx: &mut Ctx, instance: u32, name: u32, owner: u32, proc_: u32, param: u32) -> Result<i32, Fault> {
    let Some(addr) = template_address(ctx, instance, name, Enc::A)? else { return Ok(-1) };
    dialog_box(ctx, instance, addr, owner, proc_, param)
}

fn dialog_box_param_w(ctx: &mut Ctx, instance: u32, name: u32, owner: u32, proc_: u32, param: u32) -> Result<i32, Fault> {
    let Some(addr) = template_address(ctx, instance, name, Enc::W)? else { return Ok(-1) };
    dialog_box(ctx, instance, addr, owner, proc_, param)
}

fn dialog_box_indirect_param(ctx: &mut Ctx, instance: u32, template: u32, owner: u32, proc_: u32, param: u32) -> Result<i32, Fault> {
    dialog_box(ctx, instance, template, owner, proc_, param)
}

fn end_dialog(ctx: &mut Ctx, hwnd: u32, result: u32) -> bool {
    let modal = {
        let mut u = user(ctx);
        let Some(d) = u.window_mut(hwnd).and_then(|w| w.dialog.as_mut()) else {
            drop(u);
            return ctx.fail(ERROR_INVALID_WINDOW_HANDLE, false);
        };
        d.ended = true;
        d.result = result;
        d.modal
    };
    if modal {
        show_window(ctx, hwnd, SW_HIDE);
    }
    wake(ctx);
    true
}

/// Messages whose dialog procedure result is returned as is.
fn returns_directly(msg: u32) -> bool {
    matches!(msg, WM_INITDIALOG | WM_CTLCOLORMSGBOX..=WM_CTLCOLORSTATIC | 0x0039 | 0x002E | 0x002F | 0x0037)
}

pub fn def_dlg_proc(ctx: &mut Ctx, hwnd: u32, msg: u32, wparam: u32, lparam: u32, unicode: bool) -> u32 {
    let proc_ = user(ctx).window(hwnd).map_or(0, |w| extra_u32(w, DWL_DLGPROC));
    if proc_ != 0 {
        let handled = ctx.call_guest(proc_, &[hwnd, msg, wparam, lparam], CallConv::Stdcall);
        if !window_exists(ctx, hwnd) {
            return 0;
        }
        if handled != 0 {
            if returns_directly(msg) {
                return handled;
            }
            return user(ctx).window(hwnd).map_or(0, |w| extra_u32(w, DWL_MSGRESULT));
        }
    }
    match msg {
        WM_INITDIALOG => 0,
        WM_CLOSE => {
            let button = get_dlg_item(ctx, hwnd, IDCANCEL);
            post(ctx, hwnd, WM_COMMAND, make_long(IDCANCEL as i32, BN_CLICKED as i32), button);
            0
        }
        DM_GETDEFID => {
            let def = user(ctx).window(hwnd).and_then(|w| w.dialog.as_ref()).map_or(0, |d| d.def_id);
            if def != 0 { make_long(def as i32, DC_HASDEFID as i32) } else { 0 }
        }
        DM_SETDEFID => {
            if let Some(d) = user(ctx).window_mut(hwnd).and_then(|w| w.dialog.as_mut()) {
                d.def_id = wparam;
            }
            1
        }
        WM_ERASEBKGND => {
            let brush = super::super::gdi32::sys_color_brush(ctx, misc::COLOR_BTNFACE);
            let (w, h) = user(ctx).window(hwnd).map(|w| w.client_size()).unwrap_or_default();
            super::super::gdi32::fill_rect(ctx, wparam, Rect::new(0, 0, w, h), brush);
            1
        }
        _ => def_window_proc(ctx, hwnd, msg, wparam, lparam, unicode),
    }
}

fn def_dlg_proc_a(ctx: &mut Ctx, hwnd: u32, msg: u32, wparam: u32, lparam: u32) -> u32 {
    def_dlg_proc(ctx, hwnd, msg, wparam, lparam, false)
}

fn def_dlg_proc_w(ctx: &mut Ctx, hwnd: u32, msg: u32, wparam: u32, lparam: u32) -> u32 {
    def_dlg_proc(ctx, hwnd, msg, wparam, lparam, true)
}

pub fn get_dlg_item(ctx: &Ctx, hwnd: u32, id: u32) -> u32 {
    let u = user(ctx);
    u.window(hwnd)
        .and_then(|w| w.children.iter().copied().find(|&c| u.window(c).is_some_and(|cw| cw.id == id)))
        .unwrap_or(0)
}

fn get_dlg_item_import(ctx: &mut Ctx, hwnd: u32, id: u32) -> u32 {
    let item = get_dlg_item(ctx, hwnd, id);
    if item == 0 { ctx.fail(ERROR_CONTROL_ID_NOT_FOUND, 0) } else { item }
}

const ERROR_CONTROL_ID_NOT_FOUND: u32 = 1421;

fn get_dlg_ctrl_id(ctx: &mut Ctx, hwnd: u32) -> u32 {
    user(ctx).window(hwnd).map_or(0, |w| w.id)
}

fn set_dlg_item_text_a(ctx: &mut Ctx, hwnd: u32, id: u32, text: u32) -> bool {
    let item = get_dlg_item(ctx, hwnd, id);
    if item == 0 {
        return ctx.fail(ERROR_CONTROL_ID_NOT_FOUND, false);
    }
    send_ex(ctx, item, WM_SETTEXT, 0, text, false) != 0
}

fn get_dlg_item_text_a(ctx: &mut Ctx, hwnd: u32, id: u32, buf: u32, max: i32) -> Result<u32, Fault> {
    let item = get_dlg_item(ctx, hwnd, id);
    if item == 0 {
        if max > 0 {
            ctx.mem().write_u8(buf, 0)?;
        }
        return Ok(0);
    }
    Ok(send_ex(ctx, item, WM_GETTEXT, max.max(0) as u32, buf, false))
}

fn set_dlg_item_int(ctx: &mut Ctx, hwnd: u32, id: u32, value: u32, signed: bool) -> bool {
    let text = if signed { (value as i32).to_string() } else { value.to_string() };
    let item = get_dlg_item(ctx, hwnd, id);
    if item == 0 {
        return false;
    }
    let bytes = super::super::text::string_to_ansi(&text);
    ctx.with_stack_bytes(bytes.len() as u32 + 1, |ctx, at| {
        let _ = ctx.mem().write_cstr(at, &bytes);
        send_ex(ctx, item, WM_SETTEXT, 0, at, false) != 0
    })
}

fn get_dlg_item_int(ctx: &mut Ctx, hwnd: u32, id: u32, ok: u32, signed: bool) -> Result<u32, Fault> {
    let item = get_dlg_item(ctx, hwnd, id);
    let text = user(ctx).window(item).map(|w| w.text.trim().to_string()).unwrap_or_default();
    let value = if signed { text.parse::<i32>().ok().map(|v| v as u32) } else { text.parse::<u32>().ok() };
    put_u32(ctx.mem(), ok, u32::from(value.is_some()))?;
    Ok(value.unwrap_or(0))
}

fn send_dlg_item_message_a(ctx: &mut Ctx, hwnd: u32, id: u32, msg: u32, wparam: u32, lparam: u32) -> u32 {
    let item = get_dlg_item(ctx, hwnd, id);
    if item == 0 {
        return 0;
    }
    send_ex(ctx, item, msg, wparam, lparam, false)
}

fn check_dlg_button(ctx: &mut Ctx, hwnd: u32, id: u32, check: u32) -> bool {
    let item = get_dlg_item(ctx, hwnd, id);
    if item == 0 {
        return false;
    }
    send(ctx, item, BM_SETCHECK, check, 0);
    true
}

fn is_dlg_button_checked(ctx: &mut Ctx, hwnd: u32, id: u32) -> u32 {
    let item = get_dlg_item(ctx, hwnd, id);
    if item == 0 { 0 } else { send(ctx, item, BM_GETCHECK, 0, 0) }
}

fn map_dialog_rect(ctx: &mut Ctx, _hwnd: u32, rect: u32) -> Result<bool, Fault> {
    let r = Rect::read(ctx.mem(), rect)?;
    Rect::new(dlu_x(r.left), dlu_y(r.top), dlu_x(r.right), dlu_y(r.bottom)).write(ctx.mem(), rect)?;
    Ok(true)
}

fn get_dialog_base_units(_ctx: &mut Ctx) -> u32 {
    make_long(BASE_X, BASE_Y)
}

/// Keyboard navigation is not emulated; messages are left to the caller.
fn is_dialog_message(_ctx: &mut Ctx, _hwnd: u32, _msg: u32) -> bool {
    false
}
