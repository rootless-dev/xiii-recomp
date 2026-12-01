//! Window procedures of the predefined controls. They keep the state
//! guest code queries (text, selection, items, check marks, images) and
//! send the notifications it expects; only static images and text are
//! painted.

use super::super::abi::{Ctx, stdcall};
use super::super::gdi32;
use super::super::kernel32::{Enc, put_u32};
use super::super::table::HostTable;
use super::defproc::def_window_proc;
use super::message::send;
use super::paint::{begin_paint, end_paint, invalidate};
use super::window::set_window_pos;
use super::*;
use crate::mem::Fault;

pub fn register(t: &mut HostTable) {
    let u = "user32";
    t.add(u, "ButtonWndProcA", stdcall!(button_proc));
    t.add(u, "EditWndProcA", stdcall!(edit_proc));
    t.add(u, "StaticWndProcA", stdcall!(static_proc));
    t.add(u, "ListBoxWndProcA", stdcall!(list_box_proc));
    t.add(u, "ComboBoxWndProcA", stdcall!(combo_box_proc));
    t.add(u, "ControlWndProcA", stdcall!(control_proc));
}

const LB_ERR: u32 = u32::MAX;

/// Sends `WM_COMMAND(id, code)` to the control's parent.
fn notify_parent(ctx: &mut Ctx, hwnd: u32, code: u32) {
    let info = user(ctx).window(hwnd).map(|w| (w.parent, w.id, w.ex_style));
    if let Some((parent, id, _)) = info {
        send(ctx, parent, WM_COMMAND, make_long(id as i32, code as i32), hwnd);
    }
}

fn with_control<R>(ctx: &Ctx, hwnd: u32, f: impl FnOnce(&mut Window) -> R) -> Option<R> {
    user(ctx).window_mut(hwnd).map(f)
}

fn style_of(ctx: &Ctx, hwnd: u32) -> u32 {
    user(ctx).window(hwnd).map_or(0, |w| w.style)
}

// Buttons.
const BM_GETCHECK: u32 = 0x00F0;
const BM_SETCHECK: u32 = 0x00F1;
const BM_GETSTATE: u32 = 0x00F2;
const BM_SETSTATE: u32 = 0x00F3;
const BM_SETSTYLE: u32 = 0x00F4;
const BM_CLICK: u32 = 0x00F5;
const BM_GETIMAGE: u32 = 0x00F6;
const BM_SETIMAGE: u32 = 0x00F7;
const BS_AUTOCHECKBOX: u32 = 3;
const BS_AUTORADIOBUTTON: u32 = 9;
const BS_AUTO3STATE: u32 = 6;
const DLGC_BUTTON: u32 = 0x2000;

fn button_proc(ctx: &mut Ctx, hwnd: u32, msg: u32, wparam: u32, lparam: u32) -> u32 {
    with_control(ctx, hwnd, |w| {
        if matches!(w.control, Control::None) {
            w.control = Control::Button { check: 0, pushed: false };
        }
    });
    let kind = style_of(ctx, hwnd) & 0xF;
    match msg {
        BM_GETCHECK => with_control(ctx, hwnd, |w| match w.control {
            Control::Button { check, .. } => check,
            _ => 0,
        })
        .unwrap_or(0),
        BM_SETCHECK => {
            with_control(ctx, hwnd, |w| {
                if let Control::Button { check, .. } = &mut w.control {
                    *check = wparam;
                }
            });
            if wparam != 0 && kind == BS_AUTORADIOBUTTON {
                uncheck_radio_siblings(ctx, hwnd);
            }
            0
        }
        BM_GETSTATE => with_control(ctx, hwnd, |w| match w.control {
            Control::Button { check, pushed } => check | if pushed { 4 } else { 0 },
            _ => 0,
        })
        .unwrap_or(0),
        BM_SETSTATE => {
            with_control(ctx, hwnd, |w| {
                if let Control::Button { pushed, .. } = &mut w.control {
                    *pushed = wparam != 0;
                }
            });
            0
        }
        BM_SETSTYLE => {
            with_control(ctx, hwnd, |w| w.style = (w.style & !0xFFFF) | (wparam & 0xFFFF));
            0
        }
        BM_CLICK | WM_LBUTTONUP => {
            let next = match kind {
                BS_AUTOCHECKBOX => Some(u32::from(button_check(ctx, hwnd) == 0)),
                BS_AUTO3STATE => Some((button_check(ctx, hwnd) + 1) % 3),
                BS_AUTORADIOBUTTON => Some(1),
                _ => None,
            };
            if let Some(next) = next {
                button_proc(ctx, hwnd, BM_SETCHECK, next, 0);
            }
            notify_parent(ctx, hwnd, BN_CLICKED);
            0
        }
        BM_GETIMAGE => user(ctx).window(hwnd).map_or(0, |w| w.user_data),
        BM_SETIMAGE => with_control(ctx, hwnd, |w| std::mem::replace(&mut w.user_data, lparam)).unwrap_or(0),
        WM_GETDLGCODE => DLGC_BUTTON | if kind == 1 { 0x0010 } else if kind == 0 { 0x0020 } else { 0 },
        _ => def_window_proc(ctx, hwnd, msg, wparam, lparam, false),
    }
}

fn button_check(ctx: &Ctx, hwnd: u32) -> u32 {
    with_control(ctx, hwnd, |w| match w.control {
        Control::Button { check, .. } => check,
        _ => 0,
    })
    .unwrap_or(0)
}

fn uncheck_radio_siblings(ctx: &Ctx, hwnd: u32) {
    let mut u = user(ctx);
    let siblings = u.window(hwnd).and_then(|w| u.window(w.parent)).map(|p| p.children.clone()).unwrap_or_default();
    for s in siblings {
        if s == hwnd {
            continue;
        }
        if let Some(w) = u.window_mut(s)
            && w.class_atom == ATOM_BUTTON
            && w.style & 0xF == BS_AUTORADIOBUTTON
            && let Control::Button { check, .. } = &mut w.control
        {
            *check = 0;
        }
    }
}

// Edit controls.
const EM_GETSEL: u32 = 0x00B0;
const EM_SETSEL: u32 = 0x00B1;
const EM_GETRECT: u32 = 0x00B2;
const EM_GETMODIFY: u32 = 0x00B8;
const EM_SETMODIFY: u32 = 0x00B9;
const EM_GETLINECOUNT: u32 = 0x00BA;
const EM_LINEINDEX: u32 = 0x00BB;
const EM_LINELENGTH: u32 = 0x00C1;
const EM_REPLACESEL: u32 = 0x00C2;
const EM_LIMITTEXT: u32 = 0x00C5;
const EM_SETREADONLY: u32 = 0x00CF;
const EM_GETLIMITTEXT: u32 = 0x00D5;
const EN_CHANGE: u32 = 0x0300;
const ES_READONLY: u32 = 0x0800;

fn edit_state(ctx: &Ctx, hwnd: u32) -> (String, (u32, u32), u32) {
    with_control(ctx, hwnd, |w| {
        if !matches!(w.control, Control::Edit { .. }) {
            w.control = Control::Edit { sel: (0, 0), limit: 30000, modified: false };
        }
        match w.control {
            Control::Edit { sel, limit, .. } => (w.text.clone(), sel, limit),
            _ => unreachable!(),
        }
    })
    .unwrap_or_default()
}

fn set_edit(ctx: &Ctx, hwnd: u32, text: Option<String>, sel: Option<(u32, u32)>, modified: Option<bool>) {
    with_control(ctx, hwnd, |w| {
        if let Some(t) = text {
            w.text = t;
        }
        if let Control::Edit { sel: s, modified: m, .. } = &mut w.control {
            if let Some(v) = sel {
                *s = v;
            }
            if let Some(v) = modified {
                *m = v;
            }
        }
    });
}

/// Character index to byte index of `s`.
fn byte_at(s: &str, chars: u32) -> usize {
    s.char_indices().nth(chars as usize).map_or(s.len(), |(i, _)| i)
}

fn edit_proc(ctx: &mut Ctx, hwnd: u32, msg: u32, wparam: u32, lparam: u32) -> u32 {
    edit_proc_inner(ctx, hwnd, msg, wparam, lparam)
        .unwrap_or_else(|fault| super::super::trap::fatal(format_args!("edit control: {fault}")))
}

fn edit_proc_inner(ctx: &mut Ctx, hwnd: u32, msg: u32, wparam: u32, lparam: u32) -> Result<u32, Fault> {
    let (text, sel, limit) = edit_state(ctx, hwnd);
    let len = text.chars().count() as u32;
    Ok(match msg {
        WM_SETTEXT => {
            def_window_proc(ctx, hwnd, msg, wparam, lparam, false);
            set_edit(ctx, hwnd, None, Some((0, 0)), Some(false));
            invalidate(ctx, hwnd, None, true);
            notify_parent(ctx, hwnd, EN_CHANGE);
            1
        }
        EM_GETSEL => {
            put_u32(ctx.mem(), wparam, sel.0)?;
            put_u32(ctx.mem(), lparam, sel.1)?;
            make_long(sel.0.min(0xFFFF) as i32, sel.1.min(0xFFFF) as i32)
        }
        EM_SETSEL => {
            let (mut a, mut b) = (wparam as i32, lparam as i32);
            if a < 0 {
                a = 0;
                b = 0;
            }
            if b < 0 {
                b = len as i32;
            }
            let (a, b) = ((a as u32).min(len), (b as u32).min(len));
            set_edit(ctx, hwnd, None, Some((a.min(b), a.max(b))), None);
            0
        }
        EM_REPLACESEL => {
            let insert = Enc::A.read(ctx.mem(), lparam)?;
            let (a, b) = (byte_at(&text, sel.0), byte_at(&text, sel.1));
            let mut new = String::with_capacity(text.len() + insert.len());
            new.push_str(&text[..a]);
            new.push_str(&insert);
            new.push_str(&text[b..]);
            if new.chars().count() as u32 > limit.max(1) && limit != 0 {
                return Ok(0);
            }
            let caret = sel.0 + insert.chars().count() as u32;
            set_edit(ctx, hwnd, Some(new), Some((caret, caret)), Some(true));
            invalidate(ctx, hwnd, None, true);
            notify_parent(ctx, hwnd, EN_CHANGE);
            0
        }
        EM_GETMODIFY => with_control(ctx, hwnd, |w| match w.control {
            Control::Edit { modified, .. } => u32::from(modified),
            _ => 0,
        })
        .unwrap_or(0),
        EM_SETMODIFY => {
            set_edit(ctx, hwnd, None, None, Some(wparam != 0));
            0
        }
        EM_GETLINECOUNT => text.split('\n').count() as u32,
        EM_LINEINDEX => {
            let line = if wparam == u32::MAX { text[..byte_at(&text, sel.0)].matches('\n').count() as u32 } else { wparam };
            let mut index = 0u32;
            for (i, l) in text.split('\n').enumerate() {
                if i as u32 == line {
                    return Ok(index);
                }
                index += l.chars().count() as u32 + 1;
            }
            u32::MAX
        }
        EM_LINELENGTH => {
            let before = &text[..byte_at(&text, wparam)];
            let line = before.matches('\n').count();
            text.split('\n').nth(line).map_or(0, |l| l.trim_end_matches('\r').chars().count() as u32)
        }
        EM_LIMITTEXT => {
            with_control(ctx, hwnd, |w| {
                if let Control::Edit { limit, .. } = &mut w.control {
                    *limit = if wparam == 0 { 0x7FFF_FFFE } else { wparam };
                }
            });
            0
        }
        EM_GETLIMITTEXT => limit,
        EM_SETREADONLY => {
            with_control(ctx, hwnd, |w| {
                if wparam != 0 {
                    w.style |= ES_READONLY;
                } else {
                    w.style &= !ES_READONLY;
                }
            });
            1
        }
        EM_GETRECT => {
            let (w, h) = user(ctx).window(hwnd).map(|w| w.client_size()).unwrap_or_default();
            Rect::new(1, 1, w - 1, h - 1).write(ctx.mem(), lparam)?;
            0
        }
        0x00B3..=0x00B7 | 0x00BC..=0x00C0 | 0x00C3..=0x00CE | 0x00D0..=0x00D4 | 0x00D6..=0x00DA => 0,
        WM_CHAR => {
            if style_of(ctx, hwnd) & ES_READONLY != 0 {
                return Ok(0);
            }
            let c = super::super::text::cp1252_to_unicode(wparam as u8);
            let (a, b) = (byte_at(&text, sel.0), byte_at(&text, sel.1));
            let mut new = text.clone();
            let caret = if c == 8 {
                if a != b {
                    new.replace_range(a..b, "");
                    sel.0
                } else if sel.0 > 0 {
                    let p = byte_at(&text, sel.0 - 1);
                    new.replace_range(p..a, "");
                    sel.0 - 1
                } else {
                    0
                }
            } else if c >= 0x20 || c == u16::from(b'\t') || c == u16::from(b'\r') {
                let s = if c == u16::from(b'\r') { "\r\n".to_string() } else { String::from_utf16_lossy(&[c]) };
                new.replace_range(a..b, &s);
                sel.0 + s.chars().count() as u32
            } else {
                return Ok(0);
            };
            set_edit(ctx, hwnd, Some(new), Some((caret, caret)), Some(true));
            notify_parent(ctx, hwnd, EN_CHANGE);
            0
        }
        WM_GETDLGCODE => 0x0001 | 0x0002 | 0x0080 | 0x0008,
        WM_PAINT => {
            paint_text_control(ctx, hwnd, misc::COLOR_WINDOW)?;
            0
        }
        _ => def_window_proc(ctx, hwnd, msg, wparam, lparam, false),
    })
}

// Static controls.
const STM_SETICON: u32 = 0x0170;
const STM_GETICON: u32 = 0x0171;
const STM_SETIMAGE: u32 = 0x0172;
const STM_GETIMAGE: u32 = 0x0173;
const SS_TYPEMASK: u32 = 0x1F;
const SS_BITMAP: u32 = 0x0E;
const SS_CENTERIMAGE: u32 = 0x0200;
const SS_REALSIZEIMAGE: u32 = 0x0800;

fn static_image(ctx: &Ctx, hwnd: u32) -> u32 {
    with_control(ctx, hwnd, |w| match w.control {
        Control::Static { image } => image,
        _ => 0,
    })
    .unwrap_or(0)
}

fn static_proc(ctx: &mut Ctx, hwnd: u32, msg: u32, wparam: u32, lparam: u32) -> u32 {
    static_proc_inner(ctx, hwnd, msg, wparam, lparam)
        .unwrap_or_else(|fault| super::super::trap::fatal(format_args!("static control: {fault}")))
}

fn static_proc_inner(ctx: &mut Ctx, hwnd: u32, msg: u32, wparam: u32, lparam: u32) -> Result<u32, Fault> {
    Ok(match msg {
        STM_SETIMAGE | STM_SETICON => {
            let image = if msg == STM_SETICON { wparam } else { lparam };
            let old = with_control(ctx, hwnd, |w| {
                let old = static_image_of(w);
                w.control = Control::Static { image };
                old
            })
            .unwrap_or(0);
            let style = style_of(ctx, hwnd);
            if style & SS_TYPEMASK == SS_BITMAP
                && style & (SS_CENTERIMAGE | SS_REALSIZEIMAGE) != SS_CENTERIMAGE
                && let Some((w, h)) = gdi32::bitmap_size(ctx, image)
            {
                set_window_pos(ctx, hwnd, 0, 0, 0, w, h, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
            }
            invalidate(ctx, hwnd, None, true);
            old
        }
        STM_GETIMAGE | STM_GETICON => static_image(ctx, hwnd),
        WM_PAINT => {
            let style = style_of(ctx, hwnd);
            if style & SS_TYPEMASK == SS_BITMAP {
                ctx.with_stack_bytes(64, |ctx, ps| -> Result<(), Fault> {
                    let hdc = begin_paint(ctx, hwnd, ps)?;
                    let image = static_image(ctx, hwnd);
                    if hdc != 0 && image != 0 {
                        let (cw, ch) = user(ctx).window(hwnd).map(|w| w.client_size()).unwrap_or_default();
                        let (bw, bh) = gdi32::bitmap_size(ctx, image).unwrap_or((0, 0));
                        let (x, y) = if style & SS_CENTERIMAGE != 0 { ((cw - bw) / 2, (ch - bh) / 2) } else { (0, 0) };
                        gdi32::draw_bitmap(ctx, hdc, x, y, image);
                    }
                    end_paint(ctx, hwnd, ps)?;
                    Ok(())
                })?;
            } else {
                paint_text_control(ctx, hwnd, misc::COLOR_BTNFACE)?;
            }
            0
        }
        WM_SETTEXT => {
            def_window_proc(ctx, hwnd, msg, wparam, lparam, false);
            invalidate(ctx, hwnd, None, true);
            1
        }
        WM_NCHITTEST => u32::MAX,
        _ => def_window_proc(ctx, hwnd, msg, wparam, lparam, false),
    })
}

fn static_image_of(w: &Window) -> u32 {
    match w.control {
        Control::Static { image } => image,
        _ => 0,
    }
}

/// Paints a control as its background colour plus its text.
fn paint_text_control(ctx: &mut Ctx, hwnd: u32, background: u32) -> Result<(), Fault> {
    ctx.with_stack_bytes(64, |ctx, ps| -> Result<(), Fault> {
        let hdc = begin_paint(ctx, hwnd, ps)?;
        if hdc != 0 {
            let (cw, ch) = user(ctx).window(hwnd).map(|w| w.client_size()).unwrap_or_default();
            let brush = gdi32::sys_color_brush(ctx, background);
            gdi32::fill_rect(ctx, hdc, Rect::new(0, 0, cw, ch), brush);
            let text = user(ctx).window(hwnd).map(|w| w.text.clone()).unwrap_or_default();
            if !text.is_empty() {
                gdi32::text_out(ctx, hdc, 2, 1, &text);
            }
        }
        end_paint(ctx, hwnd, ps)?;
        Ok(())
    })
}

/// List operations shared by list boxes and combo boxes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ListOp {
    Add,
    Insert,
    Delete,
    Reset,
    Count,
    GetCurSel,
    SetCurSel,
    GetText,
    GetTextLen,
    GetData,
    SetData,
    Find,
    FindExact,
    Select,
    GetTop,
    SetTop,
    GetSel,
    SetSel,
    GetSelCount,
    GetSelItems,
    ItemHeight,
    Ignore,
}

fn list_op(msg: u32, combo: bool) -> Option<ListOp> {
    use ListOp::*;
    Some(if combo {
        match msg {
            0x0143 => Add,
            0x014A => Insert,
            0x0144 => Delete,
            0x014B => Reset,
            0x0146 => Count,
            0x0147 => GetCurSel,
            0x014E => SetCurSel,
            0x0148 => GetText,
            0x0149 => GetTextLen,
            0x0150 => GetData,
            0x0151 => SetData,
            0x014C => Find,
            0x0158 => FindExact,
            0x014D => Select,
            0x015B => GetTop,
            0x015C => SetTop,
            0x0154 => ItemHeight,
            0x0140..=0x0162 => Ignore,
            _ => return None,
        }
    } else {
        match msg {
            0x0180 => Add,
            0x0181 => Insert,
            0x0182 => Delete,
            0x0184 => Reset,
            0x018B => Count,
            0x0188 => GetCurSel,
            0x0186 => SetCurSel,
            0x0189 => GetText,
            0x018A => GetTextLen,
            0x0199 => GetData,
            0x019A => SetData,
            0x018F => Find,
            0x01A2 => FindExact,
            0x018C => Select,
            0x018E => GetTop,
            0x0197 => SetTop,
            0x0187 => GetSel,
            0x0185 => SetSel,
            0x0190 => GetSelCount,
            0x0191 => GetSelItems,
            0x01A1 => ItemHeight,
            0x0180..=0x01B0 => Ignore,
            _ => return None,
        }
    })
}

const LBS_SORT: u32 = 0x0002;
const CBS_SORT: u32 = 0x0100;

fn list_items(ctx: &Ctx, hwnd: u32) -> (Vec<(String, u32)>, Vec<bool>, i32, i32) {
    with_control(ctx, hwnd, |w| {
        if !matches!(w.control, Control::List { .. }) {
            w.control = Control::List { items: Vec::new(), selected: Vec::new(), cursel: -1, top: 0, dropped: false };
        }
        match &w.control {
            Control::List { items, selected, cursel, top, .. } => (items.clone(), selected.clone(), *cursel, *top),
            _ => unreachable!(),
        }
    })
    .unwrap_or_default()
}

fn store_list(ctx: &Ctx, hwnd: u32, items: Vec<(String, u32)>, selected: Vec<bool>, cursel: i32, top: i32) {
    with_control(ctx, hwnd, |w| {
        if let Control::List { items: i, selected: s, cursel: c, top: t, .. } = &mut w.control {
            *i = items;
            *s = selected;
            *c = cursel;
            *t = top;
        }
    });
}

fn find_item(items: &[(String, u32)], start: i32, needle: &str, exact: bool) -> u32 {
    let n = items.len();
    if n == 0 {
        return LB_ERR;
    }
    let first = if start < 0 || start as usize >= n { 0 } else { start as usize + 1 };
    for k in 0..n {
        let i = (first + k) % n;
        let s = &items[i].0;
        let hit = if exact { s.eq_ignore_ascii_case(needle) } else { s.to_lowercase().starts_with(&needle.to_lowercase()) };
        if hit {
            return i as u32;
        }
    }
    LB_ERR
}

fn list_proc(ctx: &mut Ctx, hwnd: u32, msg: u32, wparam: u32, lparam: u32, combo: bool) -> Result<u32, Fault> {
    let Some(op) = list_op(msg, combo) else {
        return Ok(match msg {
            WM_SETTEXT if combo => {
                def_window_proc(ctx, hwnd, msg, wparam, lparam, false);
                1
            }
            WM_GETDLGCODE => 0x0001 | 0x0004,
            _ => def_window_proc(ctx, hwnd, msg, wparam, lparam, false),
        });
    };
    let (mut items, mut selected, mut cursel, mut top) = list_items(ctx, hwnd);
    let style = style_of(ctx, hwnd);
    let sorted = style & if combo { CBS_SORT } else { LBS_SORT } != 0;
    let read_text = |ctx: &Ctx| Enc::A.read(ctx.mem(), lparam);
    let count = items.len() as u32;
    let result = match op {
        ListOp::Add | ListOp::Insert => {
            let text = read_text(ctx)?;
            let index = if op == ListOp::Add {
                if sorted {
                    items.iter().position(|(s, _)| s.to_lowercase() > text.to_lowercase()).unwrap_or(items.len())
                } else {
                    items.len()
                }
            } else if wparam == u32::MAX || wparam as usize > items.len() {
                items.len()
            } else {
                wparam as usize
            };
            items.insert(index, (text, 0));
            selected.insert(index, false);
            if cursel >= index as i32 {
                cursel += 1;
            }
            index as u32
        }
        ListOp::Delete => {
            if wparam >= count {
                LB_ERR
            } else {
                items.remove(wparam as usize);
                selected.remove(wparam as usize);
                if cursel == wparam as i32 {
                    cursel = -1;
                } else if cursel > wparam as i32 {
                    cursel -= 1;
                }
                count - 1
            }
        }
        ListOp::Reset => {
            items.clear();
            selected.clear();
            cursel = -1;
            top = 0;
            0
        }
        ListOp::Count => count,
        ListOp::GetCurSel => cursel as u32,
        ListOp::SetCurSel => {
            if wparam == u32::MAX || wparam >= count {
                cursel = -1;
                if wparam == u32::MAX { LB_ERR } else { LB_ERR }
            } else {
                cursel = wparam as i32;
                wparam
            }
        }
        ListOp::GetText => match items.get(wparam as usize) {
            Some((s, _)) => {
                Enc::A.write(ctx.mem(), lparam, s)?;
                Enc::A.len(s)
            }
            None => LB_ERR,
        },
        ListOp::GetTextLen => items.get(wparam as usize).map_or(LB_ERR, |(s, _)| Enc::A.len(s)),
        ListOp::GetData => items.get(wparam as usize).map_or(LB_ERR, |(_, d)| *d),
        ListOp::SetData => match items.get_mut(wparam as usize) {
            Some(item) => {
                item.1 = lparam;
                1
            }
            None => LB_ERR,
        },
        ListOp::Find | ListOp::FindExact | ListOp::Select => {
            let text = read_text(ctx)?;
            let found = find_item(&items, wparam as i32, &text, op == ListOp::FindExact);
            if op == ListOp::Select && found != LB_ERR {
                cursel = found as i32;
            }
            found
        }
        ListOp::GetTop => top as u32,
        ListOp::SetTop => {
            top = wparam.min(count.saturating_sub(1)) as i32;
            0
        }
        ListOp::GetSel => selected.get(wparam as usize).map_or(LB_ERR, |&s| u32::from(s) | u32::from(cursel == wparam as i32)),
        ListOp::SetSel => {
            if lparam == u32::MAX {
                selected.iter_mut().for_each(|s| *s = wparam != 0);
            } else if let Some(s) = selected.get_mut(lparam as usize) {
                *s = wparam != 0;
            }
            0
        }
        ListOp::GetSelCount => selected.iter().filter(|&&s| s).count() as u32,
        ListOp::GetSelItems => {
            let mut n = 0;
            for (i, _) in selected.iter().enumerate().filter(|(_, s)| **s).take(wparam as usize) {
                ctx.mem().write_u32(lparam + 4 * n, i as u32)?;
                n += 1;
            }
            n
        }
        ListOp::ItemHeight => 13,
        ListOp::Ignore => 0,
    };
    let text_changed = combo && matches!(op, ListOp::SetCurSel | ListOp::Select | ListOp::Reset);
    let new_text = if cursel >= 0 { items.get(cursel as usize).map(|i| i.0.clone()) } else { Some(String::new()) };
    store_list(ctx, hwnd, items, selected, cursel, top);
    if text_changed
        && let Some(t) = new_text
        && let Some(w) = user(ctx).window_mut(hwnd)
    {
        w.text = t;
    }
    Ok(result)
}

fn list_box_proc(ctx: &mut Ctx, hwnd: u32, msg: u32, wparam: u32, lparam: u32) -> u32 {
    list_proc(ctx, hwnd, msg, wparam, lparam, false)
        .unwrap_or_else(|fault| super::super::trap::fatal(format_args!("list box: {fault}")))
}

fn combo_box_proc(ctx: &mut Ctx, hwnd: u32, msg: u32, wparam: u32, lparam: u32) -> u32 {
    list_proc(ctx, hwnd, msg, wparam, lparam, true)
        .unwrap_or_else(|fault| super::super::trap::fatal(format_args!("combo box: {fault}")))
}

/// Common controls and other classes without specific behaviour.
fn control_proc(ctx: &mut Ctx, hwnd: u32, msg: u32, wparam: u32, lparam: u32) -> u32 {
    match msg {
        WM_USER..=0x7FFF => 0,
        _ => def_window_proc(ctx, hwnd, msg, wparam, lparam, false),
    }
}
