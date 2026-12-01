//! Resources: strings, icons, cursors and bitmaps from mapped modules or
//! files, and the resource directory walker the dialog and menu code use.

use super::super::abi::{Ctx, stdcall};
use super::super::gdi32;
use super::super::kernel32::Enc;
use super::super::table::HostTable;
use super::misc::SYSTEM_IMAGE_BASE;
use super::*;
use crate::mem::Fault;

pub fn register(t: &mut HostTable) {
    let u = "user32";
    t.add(u, "LoadStringA", stdcall!(load_string_a));
    t.add(u, "LoadStringW", stdcall!(load_string_w));
    t.add(u, "LoadIconA", stdcall!(load_icon_a));
    t.add(u, "LoadIconW", stdcall!(load_icon_w));
    t.add(u, "LoadCursorA", stdcall!(load_cursor_a));
    t.add(u, "LoadCursorW", stdcall!(load_cursor_w));
    t.add(u, "LoadImageA", stdcall!(load_image_a));
    t.add(u, "LoadBitmapA", stdcall!(load_bitmap_a));
    t.add(u, "DestroyIcon", stdcall!(destroy_icon));
    t.add(u, "DestroyCursor", stdcall!(destroy_icon));
}

pub const RT_CURSOR: u32 = 1;
pub const RT_BITMAP: u32 = 2;
pub const RT_ICON: u32 = 3;
pub const RT_MENU: u32 = 4;
pub const RT_DIALOG: u32 = 5;
pub const RT_STRING: u32 = 6;
pub const RT_GROUP_CURSOR: u32 = 12;
pub const RT_GROUP_ICON: u32 = 14;

/// A resource type or name: an integer id or an (upper-cased) string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResName {
    Id(u32),
    Name(String),
}

impl ResName {
    pub fn read(mem: &GuestMemory, value: u32, enc: Enc) -> Result<ResName, Fault> {
        if value < 0x1_0000 {
            return Ok(ResName::Id(value));
        }
        let s = enc.read(mem, value)?;
        Ok(match s.strip_prefix('#').and_then(|n| n.parse().ok()) {
            Some(id) => ResName::Id(id),
            None => ResName::Name(s.to_uppercase()),
        })
    }

    pub fn display(&self) -> String {
        match self {
            ResName::Id(id) => format!("#{id}"),
            ResName::Name(n) => n.clone(),
        }
    }
}

fn find_entry(mem: &GuestMemory, root: u32, dir: u32, name: &ResName) -> Result<Option<u32>, Fault> {
    let count = u32::from(mem.read_u16(dir + 12)?) + u32::from(mem.read_u16(dir + 14)?);
    for i in 0..count {
        let entry = dir + 16 + i * 8;
        let id = mem.read_u32(entry)?;
        let data = mem.read_u32(entry + 4)?;
        let matches = match name {
            ResName::Id(want) => id & 0x8000_0000 == 0 && id == *want,
            ResName::Name(want) => {
                id & 0x8000_0000 != 0 && {
                    let s = root + (id & 0x7FFF_FFFF);
                    let len = u32::from(mem.read_u16(s)?);
                    let units: Vec<u16> = (0..len).map(|k| mem.read_u16(s + 2 + 2 * k)).collect::<Result<_, _>>()?;
                    String::from_utf16_lossy(&units).to_uppercase() == *want
                }
            }
        };
        if matches {
            return Ok(Some(data));
        }
    }
    Ok(None)
}

/// Module base for an `HINSTANCE` (null is the executable).
pub fn module_base(ctx: &Ctx, instance: u32) -> Option<u32> {
    let loader = ctx.process.loader.read().unwrap();
    if instance == 0 {
        return loader.exe().map(|m| m.base);
    }
    loader.module_containing(instance).map(|m| m.base)
}

/// Guest address and size of a resource of a mapped module.
pub fn find_resource(ctx: &Ctx, instance: u32, kind: u32, name: &ResName) -> Result<Option<(u32, u32)>, Fault> {
    let Some(base) = module_base(ctx, instance) else { return Ok(None) };
    let mem = ctx.mem();
    if mem.read_u16(base).ok() != Some(0x5A4D) {
        return Ok(None);
    }
    let opt = base + mem.read_u32(base + 0x3c)? + 24;
    if mem.read_u32(opt + 92)? <= 2 {
        return Ok(None);
    }
    let rva = mem.read_u32(opt + 96 + 16)?;
    if rva == 0 {
        return Ok(None);
    }
    let root = base + rva;
    let Some(types) = find_entry(mem, root, root, &ResName::Id(kind))? else { return Ok(None) };
    let Some(names) = find_entry(mem, root, root + (types & 0x7FFF_FFFF), name)? else { return Ok(None) };
    let leaf = if names & 0x8000_0000 != 0 {
        let dir = root + (names & 0x7FFF_FFFF);
        if mem.read_u16(dir + 12)? as u32 + mem.read_u16(dir + 14)? as u32 == 0 {
            return Ok(None);
        }
        mem.read_u32(dir + 20)? & 0x7FFF_FFFF
    } else {
        names
    };
    let entry = root + leaf;
    Ok(Some((base + mem.read_u32(entry)?, mem.read_u32(entry + 4)?)))
}

fn load_string(ctx: &mut Ctx, instance: u32, id: u32, buf: u32, max: i32, enc: Enc) -> Result<i32, Fault> {
    let block = ResName::Id((id >> 4) + 1);
    let Some((mut at, size)) = find_resource(ctx, instance, RT_STRING, &block)? else {
        if max > 0 && buf != 0 {
            enc.write(ctx.mem(), buf, "")?;
        }
        return Ok(ctx.fail(ERROR_RESOURCE_NAME_NOT_FOUND, 0));
    };
    let end = at + size;
    let mem = ctx.mem();
    for _ in 0..(id & 15) {
        let len = u32::from(mem.read_u16(at)?);
        at += 2 + 2 * len;
        if at >= end {
            return Ok(0);
        }
    }
    let len = u32::from(mem.read_u16(at)?);
    let units: Vec<u16> = (0..len).map(|k| mem.read_u16(at + 2 + 2 * k)).collect::<Result<_, _>>()?;
    let s = String::from_utf16_lossy(&units);
    if max <= 0 {
        return Ok(0);
    }
    Ok(misc::copy_truncated(mem, enc, buf, max as u32, &s)? as i32)
}

fn load_string_a(ctx: &mut Ctx, instance: u32, id: u32, buf: u32, max: i32) -> Result<i32, Fault> {
    load_string(ctx, instance, id, buf, max, Enc::A)
}

fn load_string_w(ctx: &mut Ctx, instance: u32, id: u32, buf: u32, max: i32) -> Result<i32, Fault> {
    load_string(ctx, instance, id, buf, max, Enc::W)
}

/// A handle for an icon or cursor resource (or a system one).
fn load_icon_or_cursor(ctx: &mut Ctx, instance: u32, name: u32, enc: Enc, group: u32) -> Result<u32, Fault> {
    if instance == 0 || (name < 0x1_0000 && (32512..=32767).contains(&name) && module_base(ctx, instance).is_none()) {
        if name < 0x1_0000 {
            let handle = SYSTEM_IMAGE_BASE | name;
            user(ctx).icons.insert(handle, IconSource::System(name));
            return Ok(handle);
        }
        return Ok(ctx.fail(ERROR_RESOURCE_NAME_NOT_FOUND, 0));
    }
    let res = ResName::read(ctx.mem(), name, enc)?;
    if find_resource(ctx, instance, group, &res)?.is_none() {
        if name < 0x1_0000 && (32512..=32767).contains(&name) {
            let handle = SYSTEM_IMAGE_BASE | name;
            user(ctx).icons.insert(handle, IconSource::System(name));
            return Ok(handle);
        }
        return Ok(ctx.fail(ERROR_RESOURCE_NAME_NOT_FOUND, 0));
    }
    let base = module_base(ctx, instance).unwrap_or(instance);
    let source = IconSource::Resource { module: base, name: format!("{}:{}", group, res.display()) };
    let mut u = user(ctx);
    if let Some((&h, _)) = u.icons.iter().find(|(_, s)| **s == source) {
        return Ok(h);
    }
    let h = u.new_handle();
    u.icons.insert(h, source);
    Ok(h)
}

fn load_icon_a(ctx: &mut Ctx, instance: u32, name: u32) -> Result<u32, Fault> {
    load_icon_or_cursor(ctx, instance, name, Enc::A, RT_GROUP_ICON)
}

fn load_icon_w(ctx: &mut Ctx, instance: u32, name: u32) -> Result<u32, Fault> {
    load_icon_or_cursor(ctx, instance, name, Enc::W, RT_GROUP_ICON)
}

fn load_cursor_a(ctx: &mut Ctx, instance: u32, name: u32) -> Result<u32, Fault> {
    load_icon_or_cursor(ctx, instance, name, Enc::A, RT_GROUP_CURSOR)
}

fn load_cursor_w(ctx: &mut Ctx, instance: u32, name: u32) -> Result<u32, Fault> {
    load_icon_or_cursor(ctx, instance, name, Enc::W, RT_GROUP_CURSOR)
}

/// A device-dependent bitmap from an `RT_BITMAP` resource.
pub fn load_bitmap_resource(ctx: &mut Ctx, instance: u32, name: &ResName) -> Result<u32, Fault> {
    let Some((addr, _)) = find_resource(ctx, instance, RT_BITMAP, name)? else {
        return Ok(ctx.fail(ERROR_RESOURCE_NAME_NOT_FOUND, 0));
    };
    Ok(gdi32::bitmap_from_packed_dib(ctx, addr).unwrap_or(0))
}

fn load_bitmap_a(ctx: &mut Ctx, instance: u32, name: u32) -> Result<u32, Fault> {
    let res = ResName::read(ctx.mem(), name, Enc::A)?;
    load_bitmap_resource(ctx, instance, &res)
}

const IMAGE_BITMAP: u32 = 0;
const IMAGE_ICON: u32 = 1;
const IMAGE_CURSOR: u32 = 2;
const LR_LOADFROMFILE: u32 = 0x0010;

/// Reads a guest file through the process file system.
fn read_guest_file(ctx: &Ctx, path: &str) -> Option<Vec<u8>> {
    let host = ctx.process.fs.lock().unwrap().resolve_existing(path).ok()?;
    std::fs::read(host).ok()
}

#[allow(clippy::too_many_arguments)]
fn load_image_a(ctx: &mut Ctx, instance: u32, name: u32, kind: u32, _cx: i32, _cy: i32, flags: u32) -> Result<u32, Fault> {
    if flags & LR_LOADFROMFILE != 0 {
        let path = Enc::A.read(ctx.mem(), name)?;
        let Some(data) = read_guest_file(ctx, &path) else {
            return Ok(ctx.fail(super::super::kernel32::ERROR_FILE_NOT_FOUND, 0));
        };
        return Ok(match kind {
            IMAGE_BITMAP => {
                // Skip the BITMAPFILEHEADER and decode the packed DIB.
                if data.len() < 14 || &data[..2] != b"BM" {
                    0
                } else {
                    gdi32::bitmap_from_bytes(ctx, &data[14..]).unwrap_or(0)
                }
            }
            _ => {
                let mut u = user(ctx);
                let h = u.new_handle();
                u.icons.insert(h, IconSource::Resource { module: 0, name: path });
                h
            }
        });
    }
    match kind {
        IMAGE_BITMAP => {
            let res = ResName::read(ctx.mem(), name, Enc::A)?;
            load_bitmap_resource(ctx, instance, &res)
        }
        IMAGE_ICON => load_icon_or_cursor(ctx, instance, name, Enc::A, RT_GROUP_ICON),
        IMAGE_CURSOR => load_icon_or_cursor(ctx, instance, name, Enc::A, RT_GROUP_CURSOR),
        _ => Ok(0),
    }
}

fn destroy_icon(ctx: &mut Ctx, handle: u32) -> bool {
    let mut u = user(ctx);
    if handle & 0xFFFF_0000 == SYSTEM_IMAGE_BASE {
        return true;
    }
    u.icons.remove(&handle).is_some()
}
