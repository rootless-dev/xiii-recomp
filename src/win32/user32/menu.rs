//! Menus: kept as item lists so that guest code can build, query and
//! check them. Nothing is drawn and `TrackPopupMenu` selects nothing.

use super::super::abi::{Ctx, stdcall};
use super::super::kernel32::Enc;
use super::super::table::HostTable;
use super::resources::{RT_MENU, ResName, find_resource};
use super::window::set_window_pos;
use super::*;
use crate::mem::Fault;

pub fn register(t: &mut HostTable) {
    let u = "user32";
    t.add(u, "LoadMenuA", stdcall!(load_menu_a));
    t.add(u, "CreateMenu", stdcall!(create_menu));
    t.add(u, "CreatePopupMenu", stdcall!(create_popup_menu));
    t.add(u, "DestroyMenu", stdcall!(destroy_menu));
    t.add(u, "AppendMenuA", stdcall!(append_menu_a));
    t.add(u, "GetSubMenu", stdcall!(get_sub_menu));
    t.add(u, "GetMenuItemCount", stdcall!(get_menu_item_count));
    t.add(u, "GetMenuItemID", stdcall!(get_menu_item_id));
    t.add(u, "GetMenuItemInfoA", stdcall!(get_menu_item_info_a));
    t.add(u, "SetMenuItemInfoA", stdcall!(set_menu_item_info_a));
    t.add(u, "CheckMenuItem", stdcall!(check_menu_item));
    t.add(u, "EnableMenuItem", stdcall!(enable_menu_item));
    t.add(u, "GetMenuState", stdcall!(get_menu_state));
    t.add(u, "GetMenu", stdcall!(get_menu));
    t.add(u, "SetMenu", stdcall!(set_menu));
    t.add(u, "DrawMenuBar", stdcall!(draw_menu_bar));
    t.add(u, "TrackPopupMenu", stdcall!(track_popup_menu));
}

const MF_GRAYED: u32 = 0x0001;
const MF_DISABLED: u32 = 0x0002;
const MF_CHECKED: u32 = 0x0008;
const MF_POPUP: u32 = 0x0010;
const MF_END: u32 = 0x0080;
const MF_BYPOSITION: u32 = 0x0400;
const MF_SEPARATOR: u32 = 0x0800;
const MF_STRING_MASK: u32 = 0x0004 | 0x0100 | MF_SEPARATOR;

const MIIM_STATE: u32 = 0x0001;
const MIIM_ID: u32 = 0x0002;
const MIIM_SUBMENU: u32 = 0x0004;
const MIIM_DATA: u32 = 0x0020;
const MIIM_TYPE: u32 = 0x0010;
const MIIM_STRING: u32 = 0x0040;
const MIIM_FTYPE: u32 = 0x0100;

/// Parses a standard `MENUITEMTEMPLATE` list into menus.
fn parse_items(u: &mut UserState, mem: &GuestMemory, at: &mut u32, popup: bool) -> Result<u32, Fault> {
    let handle = u.new_handle();
    let mut menu = Menu { items: Vec::new(), popup };
    loop {
        let flags = u32::from(mem.read_u16(*at)?);
        *at += 2;
        let id = if flags & MF_POPUP == 0 {
            let id = u32::from(mem.read_u16(*at)?);
            *at += 2;
            id
        } else {
            0
        };
        let units = mem.read_wstr(*at)?;
        *at += 2 * (units.len() as u32 + 1);
        let text = String::from_utf16_lossy(&units);
        let submenu = if flags & MF_POPUP != 0 { parse_items(u, mem, at, true)? } else { 0 };
        let separator = flags & MF_POPUP == 0 && id == 0 && text.is_empty();
        menu.items.push(MenuItem {
            id,
            text,
            flags: (flags & !(MF_END | MF_POPUP)) | if separator { MF_SEPARATOR } else { 0 },
            state: flags & (MF_GRAYED | MF_DISABLED | MF_CHECKED),
            submenu,
            data: 0,
        });
        if flags & MF_END != 0 {
            break;
        }
    }
    u.menus.insert(handle, menu);
    Ok(handle)
}

fn load_menu_a(ctx: &mut Ctx, instance: u32, name: u32) -> Result<u32, Fault> {
    let res = ResName::read(ctx.mem(), name, Enc::A)?;
    let Some((addr, _)) = find_resource(ctx, instance, RT_MENU, &res)? else {
        return Ok(ctx.fail(ERROR_RESOURCE_NAME_NOT_FOUND, 0));
    };
    let mem = ctx.mem();
    let version = mem.read_u16(addr)?;
    if version != 0 {
        return Ok(ctx.fail(ERROR_RESOURCE_NAME_NOT_FOUND, 0));
    }
    let mut at = addr + 4 + u32::from(mem.read_u16(addr + 2)?);
    let mut u = user(ctx);
    parse_items(&mut u, mem, &mut at, false)
}

fn create_menu(ctx: &mut Ctx) -> u32 {
    let mut u = user(ctx);
    let h = u.new_handle();
    u.menus.insert(h, Menu::default());
    h
}

fn create_popup_menu(ctx: &mut Ctx) -> u32 {
    let mut u = user(ctx);
    let h = u.new_handle();
    u.menus.insert(h, Menu { items: Vec::new(), popup: true });
    h
}

fn destroy_menu(ctx: &mut Ctx, menu: u32) -> bool {
    let mut u = user(ctx);
    let Some(m) = u.menus.remove(&menu) else {
        drop(u);
        return ctx.fail(ERROR_INVALID_MENU_HANDLE, false);
    };
    let mut pending: Vec<u32> = m.items.iter().map(|i| i.submenu).filter(|&s| s != 0).collect();
    while let Some(s) = pending.pop() {
        if let Some(sub) = u.menus.remove(&s) {
            pending.extend(sub.items.iter().map(|i| i.submenu).filter(|&s| s != 0));
        }
    }
    true
}

fn append_menu_a(ctx: &mut Ctx, menu: u32, flags: u32, id: u32, item: u32) -> Result<bool, Fault> {
    let text = if flags & MF_STRING_MASK == 0 && item != 0 { Enc::A.read(ctx.mem(), item)? } else { String::new() };
    let mut u = user(ctx);
    let Some(m) = u.menus.get_mut(&menu) else { return Ok(false) };
    let popup = flags & MF_POPUP != 0;
    m.items.push(MenuItem {
        id: if popup { 0 } else { id },
        text,
        flags: flags & !(MF_POPUP | MF_GRAYED | MF_DISABLED | MF_CHECKED),
        state: flags & (MF_GRAYED | MF_DISABLED | MF_CHECKED),
        submenu: if popup { id } else { 0 },
        data: 0,
    });
    Ok(true)
}

/// Finds an item by position or (recursively) by command id; returns the
/// owning menu and index.
fn locate(u: &UserState, menu: u32, item: u32, by_position: bool) -> Option<(u32, usize)> {
    let m = u.menus.get(&menu)?;
    if by_position {
        return ((item as usize) < m.items.len()).then_some((menu, item as usize));
    }
    for (i, it) in m.items.iter().enumerate() {
        if it.submenu == 0 && it.id == item && it.flags & MF_SEPARATOR == 0 {
            return Some((menu, i));
        }
        if it.submenu != 0
            && let Some(found) = locate(u, it.submenu, item, false)
        {
            return Some(found);
        }
    }
    None
}

fn get_sub_menu(ctx: &mut Ctx, menu: u32, pos: i32) -> u32 {
    let u = user(ctx);
    u.menus.get(&menu).and_then(|m| m.items.get(pos as usize)).map_or(0, |i| i.submenu)
}

fn get_menu_item_count(ctx: &mut Ctx, menu: u32) -> i32 {
    let u = user(ctx);
    match u.menus.get(&menu) {
        Some(m) => m.items.len() as i32,
        None => {
            drop(u);
            ctx.fail(ERROR_INVALID_MENU_HANDLE, -1)
        }
    }
}

fn get_menu_item_id(ctx: &mut Ctx, menu: u32, pos: i32) -> u32 {
    let u = user(ctx);
    u.menus
        .get(&menu)
        .and_then(|m| m.items.get(pos as usize))
        .map_or(u32::MAX, |i| if i.submenu != 0 { u32::MAX } else { i.id })
}

fn get_menu_item_info_a(ctx: &mut Ctx, menu: u32, item: u32, by_position: bool, info: u32) -> Result<bool, Fault> {
    let found = {
        let u = user(ctx);
        locate(&u, menu, item, by_position).map(|(m, i)| u.menus[&m].items[i].clone())
    };
    let Some(it) = found else { return Ok(false) };
    let mem = ctx.mem();
    let mask = mem.read_u32(info + 4)?;
    if mask & (MIIM_TYPE | MIIM_FTYPE) != 0 {
        mem.write_u32(info + 8, it.flags & MF_SEPARATOR)?;
    }
    if mask & MIIM_STATE != 0 {
        mem.write_u32(info + 12, it.state)?;
    }
    if mask & MIIM_ID != 0 {
        mem.write_u32(info + 16, it.id)?;
    }
    if mask & MIIM_SUBMENU != 0 {
        mem.write_u32(info + 20, it.submenu)?;
    }
    if mask & MIIM_DATA != 0 {
        mem.write_u32(info + 32, it.data)?;
    }
    if mask & (MIIM_TYPE | MIIM_STRING) != 0 && it.flags & MF_SEPARATOR == 0 {
        let buf = mem.read_u32(info + 36)?;
        let cch = mem.read_u32(info + 40)?;
        if buf != 0 && cch != 0 {
            let n = misc::copy_truncated(mem, Enc::A, buf, cch, &it.text)?;
            mem.write_u32(info + 40, n)?;
        } else {
            mem.write_u32(info + 40, Enc::A.len(&it.text))?;
        }
    }
    Ok(true)
}

fn set_menu_item_info_a(ctx: &mut Ctx, menu: u32, item: u32, by_position: bool, info: u32) -> Result<bool, Fault> {
    let mem = ctx.mem();
    let mask = mem.read_u32(info + 4)?;
    let fields = [
        mem.read_u32(info + 8)?,
        mem.read_u32(info + 12)?,
        mem.read_u32(info + 16)?,
        mem.read_u32(info + 20)?,
        mem.read_u32(info + 32)?,
        mem.read_u32(info + 36)?,
    ];
    let text = if mask & (MIIM_TYPE | MIIM_STRING) != 0 && fields[0] & MF_STRING_MASK == 0 && fields[5] != 0 {
        Some(Enc::A.read(mem, fields[5])?)
    } else {
        None
    };
    let mut u = user(ctx);
    let Some((m, i)) = locate(&u, menu, item, by_position) else { return Ok(false) };
    let it = &mut u.menus.get_mut(&m).unwrap().items[i];
    if mask & (MIIM_TYPE | MIIM_FTYPE) != 0 {
        it.flags = (it.flags & !MF_SEPARATOR) | (fields[0] & MF_SEPARATOR);
    }
    if mask & MIIM_STATE != 0 {
        it.state = fields[1];
    }
    if mask & MIIM_ID != 0 {
        it.id = fields[2];
    }
    if mask & MIIM_SUBMENU != 0 {
        it.submenu = fields[3];
    }
    if mask & MIIM_DATA != 0 {
        it.data = fields[4];
    }
    if let Some(text) = text {
        it.text = text;
    }
    Ok(true)
}

/// Returns the previous check state, or -1 when the item does not exist.
fn check_menu_item(ctx: &mut Ctx, menu: u32, item: u32, flags: u32) -> u32 {
    let mut u = user(ctx);
    let Some((m, i)) = locate(&u, menu, item, flags & MF_BYPOSITION != 0) else { return u32::MAX };
    let it = &mut u.menus.get_mut(&m).unwrap().items[i];
    let old = it.state & MF_CHECKED;
    it.state = (it.state & !MF_CHECKED) | (flags & MF_CHECKED);
    old
}

fn enable_menu_item(ctx: &mut Ctx, menu: u32, item: u32, flags: u32) -> u32 {
    let mut u = user(ctx);
    let Some((m, i)) = locate(&u, menu, item, flags & MF_BYPOSITION != 0) else { return u32::MAX };
    let it = &mut u.menus.get_mut(&m).unwrap().items[i];
    let old = it.state & (MF_GRAYED | MF_DISABLED);
    it.state = (it.state & !(MF_GRAYED | MF_DISABLED)) | (flags & (MF_GRAYED | MF_DISABLED));
    old
}

fn get_menu_state(ctx: &mut Ctx, menu: u32, item: u32, flags: u32) -> u32 {
    let u = user(ctx);
    let Some((m, i)) = locate(&u, menu, item, flags & MF_BYPOSITION != 0) else { return u32::MAX };
    let it = &u.menus[&m].items[i];
    if it.submenu != 0 {
        let count = u.menus.get(&it.submenu).map_or(0, |s| s.items.len() as u32);
        (count << 8) | MF_POPUP | (it.state & 0xFF)
    } else {
        it.state | (it.flags & MF_SEPARATOR)
    }
}

fn get_menu(ctx: &mut Ctx, hwnd: u32) -> u32 {
    user(ctx).window(hwnd).filter(|w| !w.is_child()).map_or(0, |w| w.menu)
}

fn set_menu(ctx: &mut Ctx, hwnd: u32, menu: u32) -> bool {
    {
        let mut u = user(ctx);
        let Some(w) = u.window_mut(hwnd).filter(|w| !w.is_child()) else { return false };
        w.menu = menu;
    }
    set_window_pos(ctx, hwnd, 0, 0, 0, 0, 0, SWP_NOSIZE | SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED);
    true
}

fn draw_menu_bar(_ctx: &mut Ctx, _hwnd: u32) -> bool {
    true
}

#[allow(clippy::too_many_arguments)]
fn track_popup_menu(ctx: &mut Ctx, menu: u32, _flags: u32, _x: i32, _y: i32, _reserved: i32, _hwnd: u32, rect: u32) -> Result<u32, Fault> {
    if rect != 0 {
        let _ = Rect::read(ctx.mem(), rect)?;
    }
    if !user(ctx).menus.contains_key(&menu) {
        return Ok(ctx.fail(ERROR_INVALID_MENU_HANDLE, 0));
    }
    Ok(0)
}
