//! Update regions and painting: `InvalidateRect`, `BeginPaint`,
//! `GetDC` and friends. Update regions are kept as bounding rectangles.

use super::super::abi::{Ctx, stdcall};
use super::super::gdi32;
use super::super::kernel32::write_u32s;
use super::super::table::HostTable;
use super::message::send;
use super::*;
use crate::mem::Fault;

pub fn register(t: &mut HostTable) {
    let u = "user32";
    t.add(u, "InvalidateRect", stdcall!(invalidate_rect));
    t.add(u, "ValidateRect", stdcall!(validate_rect));
    t.add(u, "GetUpdateRect", stdcall!(get_update_rect));
    t.add(u, "UpdateWindow", stdcall!(update_window_import));
    t.add(u, "RedrawWindow", stdcall!(redraw_window));
    t.add(u, "BeginPaint", stdcall!(begin_paint_import));
    t.add(u, "EndPaint", stdcall!(end_paint_import));
    t.add(u, "GetDC", stdcall!(get_dc));
    t.add(u, "GetWindowDC", stdcall!(get_dc));
    t.add(u, "GetDCEx", stdcall!(get_dc_ex));
    t.add(u, "ReleaseDC", stdcall!(release_dc));
}

/// Adds `rect` (client coordinates, `None` for the whole client area) to
/// the update region.
pub fn invalidate(ctx: &Ctx, hwnd: u32, rect: Option<Rect>, erase: bool) -> bool {
    let mut u = user(ctx);
    let Some(w) = u.window_mut(hwnd) else { return false };
    let (cw, ch) = w.client_size();
    let full = Rect::new(0, 0, cw, ch);
    let r = rect.map_or(full, |r| r.intersect(&full));
    if r.is_empty() {
        return true;
    }
    w.update = Some(w.update.map_or(r, |u| u.union(&r)));
    w.erase |= erase;
    drop(u);
    wake(ctx);
    true
}

fn invalidate_rect(ctx: &mut Ctx, hwnd: u32, rect: u32, erase: bool) -> Result<bool, Fault> {
    let r = if rect == 0 { None } else { Some(Rect::read(ctx.mem(), rect)?) };
    if hwnd == 0 {
        let all: Vec<u32> = {
            let u = user(ctx);
            u.windows.keys().copied().filter(|&h| h != u.desktop).collect()
        };
        for h in all {
            invalidate(ctx, h, None, erase);
        }
        return Ok(true);
    }
    Ok(invalidate(ctx, hwnd, r, erase))
}

fn validate_rect(ctx: &mut Ctx, hwnd: u32, rect: u32) -> Result<bool, Fault> {
    let r = if rect == 0 { None } else { Some(Rect::read(ctx.mem(), rect)?) };
    let mut u = user(ctx);
    let Some(w) = u.window_mut(hwnd) else { return Ok(false) };
    match (w.update, r) {
        (Some(update), Some(r)) if !(r.left <= update.left && r.top <= update.top && r.right >= update.right && r.bottom >= update.bottom) => {}
        _ => {
            w.update = None;
            w.erase = false;
        }
    }
    Ok(true)
}

fn get_update_rect(ctx: &mut Ctx, hwnd: u32, rect: u32, erase: bool) -> Result<bool, Fault> {
    let update = user(ctx).window(hwnd).and_then(|w| w.update);
    if rect != 0 {
        update.unwrap_or_default().write(ctx.mem(), rect)?;
    }
    if erase && update.is_some() {
        let pending = user(ctx).window(hwnd).is_some_and(|w| w.erase);
        if pending {
            let hdc = gdi32::window_dc(ctx, hwnd, None);
            send(ctx, hwnd, WM_ERASEBKGND, hdc, 0);
            gdi32::release_window_dc(ctx, hdc);
            if let Some(w) = user(ctx).window_mut(hwnd) {
                w.erase = false;
            }
        }
    }
    Ok(update.is_some())
}

/// Sends `WM_PAINT` now if the window has an update region.
pub fn update_window(ctx: &mut Ctx, hwnd: u32) -> bool {
    let needs = {
        let u = user(ctx);
        u.window(hwnd).is_some_and(|w| w.update.is_some()) && u.really_visible(hwnd)
    };
    if needs {
        send(ctx, hwnd, WM_PAINT, 0, 0);
    }
    user(ctx).window(hwnd).is_some()
}

fn update_window_import(ctx: &mut Ctx, hwnd: u32) -> bool {
    update_window(ctx, hwnd)
}

const RDW_INVALIDATE: u32 = 0x0001;
const RDW_ERASE: u32 = 0x0004;
const RDW_VALIDATE: u32 = 0x0008;
const RDW_ALLCHILDREN: u32 = 0x0080;
const RDW_UPDATENOW: u32 = 0x0100;

fn redraw_window(ctx: &mut Ctx, hwnd: u32, rect: u32, _region: u32, flags: u32) -> Result<bool, Fault> {
    let hwnd = if hwnd == 0 { user(ctx).desktop } else { hwnd };
    let r = if rect == 0 { None } else { Some(Rect::read(ctx.mem(), rect)?) };
    let targets = if flags & RDW_ALLCHILDREN != 0 { user(ctx).subtree(hwnd) } else { vec![hwnd] };
    for (i, h) in targets.iter().enumerate() {
        let rect = if i == 0 { r } else { None };
        if flags & RDW_INVALIDATE != 0 {
            invalidate(ctx, *h, rect, flags & RDW_ERASE != 0);
        } else if flags & RDW_VALIDATE != 0
            && let Some(w) = user(ctx).window_mut(*h)
        {
            w.update = None;
        }
    }
    if flags & RDW_UPDATENOW != 0 {
        for h in targets {
            update_window(ctx, h);
        }
    }
    Ok(true)
}

/// Fills the `PAINTSTRUCT` at `ps`, erasing the background when needed,
/// and validates the window.
pub fn begin_paint(ctx: &mut Ctx, hwnd: u32, ps: u32) -> Result<u32, Fault> {
    let (update, erase) = {
        let mut u = user(ctx);
        let Some(w) = u.window_mut(hwnd) else { return Ok(0) };
        let (cw, ch) = w.client_size();
        let update = w.update.take().unwrap_or_default();
        let erase = std::mem::take(&mut w.erase);
        (update.intersect(&Rect::new(0, 0, cw, ch)), erase)
    };
    let hdc = gdi32::window_dc(ctx, hwnd, Some(update));
    let mut erased = false;
    if erase {
        erased = send(ctx, hwnd, WM_ERASEBKGND, hdc, 0) != 0;
    }
    ctx.mem().fill(ps, 64, 0)?;
    write_u32s(ctx.mem(), ps, &[hdc, u32::from(!erased)])?;
    update.write(ctx.mem(), ps + 8)?;
    Ok(hdc)
}

pub fn end_paint(ctx: &mut Ctx, _hwnd: u32, ps: u32) -> Result<bool, Fault> {
    let hdc = ctx.mem().read_u32(ps)?;
    gdi32::release_window_dc(ctx, hdc);
    Ok(true)
}

fn begin_paint_import(ctx: &mut Ctx, hwnd: u32, ps: u32) -> Result<u32, Fault> {
    begin_paint(ctx, hwnd, ps)
}

fn end_paint_import(ctx: &mut Ctx, hwnd: u32, ps: u32) -> Result<bool, Fault> {
    end_paint(ctx, hwnd, ps)
}

fn get_dc(ctx: &mut Ctx, hwnd: u32) -> u32 {
    if hwnd != 0 && !super::window::window_exists(ctx, hwnd) {
        return ctx.fail(ERROR_INVALID_WINDOW_HANDLE, 0);
    }
    gdi32::window_dc(ctx, hwnd, None)
}

fn get_dc_ex(ctx: &mut Ctx, hwnd: u32, _region: u32, _flags: u32) -> u32 {
    get_dc(ctx, hwnd)
}

fn release_dc(ctx: &mut Ctx, _hwnd: u32, hdc: u32) -> u32 {
    u32::from(gdi32::release_window_dc(ctx, hdc))
}
