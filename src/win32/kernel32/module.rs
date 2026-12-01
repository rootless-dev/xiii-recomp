//! Modules: handles, file names, dynamic loading, exports and resources.
//!
//! Every game module is mapped at start-up, so `LoadLibrary` only looks
//! modules up; DLL entry points are run by the start-up sequence, not here.
//! A system DLL resolves to its pseudo-module, and `GetProcAddress` on it
//! succeeds only for symbols the host implements, so callers fall back to
//! their alternatives instead of calling a trap.

use std::collections::HashSet;
use std::sync::Mutex;

use super::{Enc, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_HANDLE, ERROR_MOD_NOT_FOUND, ERROR_PROC_NOT_FOUND};
use super::{ERROR_RESOURCE_DATA_NOT_FOUND, ERROR_RESOURCE_NAME_NOT_FOUND, ERROR_RESOURCE_TYPE_NOT_FOUND};
use crate::mem::{Fault, GuestMemory};
use crate::pe::ImportSymbol;
use crate::win32::abi::{Ctx, stdcall};
use crate::import_names::normalize_dll;
use crate::win32::table::HostTable;

pub fn register(t: &mut HostTable) {
    let k = "kernel32";
    t.add(k, "GetModuleHandleA", stdcall!(get_module_handle_a));
    t.add(k, "GetModuleHandleW", stdcall!(get_module_handle_w));
    t.add(k, "GetModuleFileNameA", stdcall!(get_module_file_name_a));
    t.add(k, "GetModuleFileNameW", stdcall!(get_module_file_name_w));
    t.add(k, "LoadLibraryA", stdcall!(load_library_a));
    t.add(k, "LoadLibraryW", stdcall!(load_library_w));
    t.add(k, "LoadLibraryExA", stdcall!(load_library_ex_a));
    t.add(k, "LoadLibraryExW", stdcall!(load_library_ex_w));
    t.add(k, "GetProcAddress", stdcall!(get_proc_address));
    t.add(k, "FreeLibrary", stdcall!(free_library));
    t.add(k, "DisableThreadLibraryCalls", stdcall!(disable_thread_library_calls));
    t.add(k, "FindResourceA", stdcall!(find_resource_a));
    t.add(k, "FindResourceW", stdcall!(find_resource_w));
    t.add(k, "LoadResource", stdcall!(load_resource));
    t.add(k, "LockResource", stdcall!(lock_resource));
    t.add(k, "SizeofResource", stdcall!(sizeof_resource));
    t.add(k, "FreeResource", stdcall!(free_resource));
}

/// Module base for a module handle argument (`NULL` is the executable).
fn module_base(ctx: &Ctx, handle: u32) -> Option<u32> {
    let loader = ctx.process.loader.read().unwrap();
    if handle == 0 {
        return loader.exe().map(|m| m.base);
    }
    loader.module_by_base(handle).map(|m| m.base)
}

fn get_module_handle(ctx: &mut Ctx, name: u32, enc: Enc) -> Result<u32, Fault> {
    if name == 0 {
        return Ok(module_base(ctx, 0).unwrap_or(0));
    }
    let name = enc.read(ctx.mem(), name)?;
    let key = normalize_dll(&name);
    let found = ctx.process.loader.read().unwrap().module_by_name(&key).map(|m| m.base);
    let found = match found {
        Some(base) => Some(base),
        // Always present in a Windows process.
        None if key == "kernel32" || key == "ntdll" => {
            ctx.process.loader.write().unwrap().host_module(ctx.mem(), &key)
        }
        None => None,
    };
    Ok(found.unwrap_or_else(|| ctx.fail(ERROR_MOD_NOT_FOUND, 0)))
}

fn get_module_handle_a(ctx: &mut Ctx, name: u32) -> Result<u32, Fault> {
    get_module_handle(ctx, name, Enc::A)
}

fn get_module_handle_w(ctx: &mut Ctx, name: u32) -> Result<u32, Fault> {
    get_module_handle(ctx, name, Enc::W)
}

/// Copies the module path, truncating with a terminator when the buffer is
/// short (and then returning `size` with `ERROR_INSUFFICIENT_BUFFER`).
fn get_module_file_name(ctx: &mut Ctx, handle: u32, buf: u32, size: u32, enc: Enc) -> Result<u32, Fault> {
    let path = {
        let loader = ctx.process.loader.read().unwrap();
        let module = if handle == 0 { loader.exe() } else { loader.module_by_base(handle) };
        module.map(|m| m.guest_path.clone())
    };
    let Some(path) = path else { return Ok(ctx.fail(ERROR_MOD_NOT_FOUND, 0)) };
    if size == 0 {
        return Ok(ctx.fail(ERROR_INSUFFICIENT_BUFFER, 0));
    }
    let units = enc.encode(&path);
    let len = units.len() as u32 / enc.unit();
    if len < size {
        enc.write(ctx.mem(), buf, &path)?;
        return Ok(len);
    }
    let keep = ((size - 1) * enc.unit()) as usize;
    let mut out = units[..keep].to_vec();
    out.extend(std::iter::repeat_n(0, enc.unit() as usize));
    ctx.mem().write_bytes(buf, &out)?;
    Ok(ctx.fail(ERROR_INSUFFICIENT_BUFFER, size))
}

fn get_module_file_name_a(ctx: &mut Ctx, handle: u32, buf: u32, size: u32) -> Result<u32, Fault> {
    get_module_file_name(ctx, handle, buf, size, Enc::A)
}

fn get_module_file_name_w(ctx: &mut Ctx, handle: u32, buf: u32, size: u32) -> Result<u32, Fault> {
    get_module_file_name(ctx, handle, buf, size, Enc::W)
}

fn load_library(ctx: &mut Ctx, name: u32, enc: Enc) -> Result<u32, Fault> {
    let name = enc.read(ctx.mem(), name)?;
    let file = name.rsplit(['\\', '/']).next().unwrap_or(&name).trim_end_matches('.');
    let found = ctx.process.loader.write().unwrap().host_module(ctx.mem(), file);
    match found {
        Some(base) => {
            ctx.process.initialize_module(ctx.cpu, base);
            Ok(base)
        }
        None => {
            report_failed_load(ctx, &name);
            Ok(ctx.fail(ERROR_MOD_NOT_FOUND, 0))
        }
    }
}

/// Probing for a DLL that is not there is normal (the engine looks for a
/// native module behind every script package), so only a file that exists
/// but cannot be loaded, or a missing system DLL named without a path, is
/// reported, once per name.
fn report_failed_load(ctx: &Ctx, name: &str) {
    static REPORTED: Mutex<Option<HashSet<String>>> = Mutex::new(None);
    let exists = ctx.process.fs.lock().unwrap().resolve_existing(name).is_ok();
    if !exists && name.contains(['\\', '/']) {
        return;
    }
    if REPORTED.lock().unwrap().get_or_insert_default().insert(name.to_ascii_lowercase()) {
        let why = if exists { "not a game module or system DLL that can be loaded" } else { "no such system DLL" };
        eprintln!("xiii-recomp: LoadLibrary({name}) failed: {why}");
    }
}

fn load_library_a(ctx: &mut Ctx, name: u32) -> Result<u32, Fault> {
    load_library(ctx, name, Enc::A)
}

fn load_library_w(ctx: &mut Ctx, name: u32) -> Result<u32, Fault> {
    load_library(ctx, name, Enc::W)
}

fn load_library_ex_a(ctx: &mut Ctx, name: u32, _file: u32, _flags: u32) -> Result<u32, Fault> {
    load_library(ctx, name, Enc::A)
}

fn load_library_ex_w(ctx: &mut Ctx, name: u32, _file: u32, _flags: u32) -> Result<u32, Fault> {
    load_library(ctx, name, Enc::W)
}

fn get_proc_address(ctx: &mut Ctx, handle: u32, name: u32) -> Result<u32, Fault> {
    let Some(base) = module_base(ctx, handle) else { return Ok(ctx.fail(ERROR_INVALID_HANDLE, 0)) };
    let symbol = if name < 0x1_0000 {
        ImportSymbol::Ordinal(name as u16)
    } else {
        ImportSymbol::Name(String::from_utf8_lossy(&ctx.mem().read_cstr(name)?).into_owned())
    };
    let mut loader = ctx.process.loader.write().unwrap();
    let found = loader.get_proc_address(ctx.mem(), base, &symbol);
    let module = loader.module_by_base(base).map(|m| (m.name.clone(), m.host));
    drop(loader);
    match found {
        Some(addr) => Ok(addr),
        None => {
            static REPORTED: Mutex<Option<HashSet<String>>> = Mutex::new(None);
            if let Some((module, true)) = module {
                let line = format!("GetProcAddress({module}, {symbol:?})");
                if REPORTED.lock().unwrap().get_or_insert_default().insert(line.clone()) {
                    eprintln!("xiii-recomp: {line}: not implemented, returning NULL");
                }
            }
            Ok(ctx.fail(ERROR_PROC_NOT_FOUND, 0))
        }
    }
}

fn free_library(ctx: &mut Ctx, handle: u32) -> bool {
    module_base(ctx, handle).is_some() || ctx.fail(ERROR_INVALID_HANDLE, false)
}

fn disable_thread_library_calls(ctx: &mut Ctx, handle: u32) -> bool {
    match module_base(ctx, handle) {
        Some(base) => {
            ctx.process.no_thread_calls.lock().unwrap().insert(base);
            true
        }
        None => ctx.fail(ERROR_INVALID_HANDLE, false),
    }
}

/// A resource type or name argument: an integer id or a string.
enum ResId {
    Id(u32),
    Name(String),
}

fn res_id(mem: &GuestMemory, value: u32, enc: Enc) -> Result<ResId, Fault> {
    if value < 0x1_0000 {
        return Ok(ResId::Id(value));
    }
    let s = enc.read(mem, value)?;
    Ok(match s.strip_prefix('#').and_then(|n| n.parse().ok()) {
        Some(id) => ResId::Id(id),
        None => ResId::Name(s.to_uppercase()),
    })
}

/// Looks `id` up in the resource directory at `dir` (guest address);
/// returns the entry's `OffsetToData` field.
fn find_entry(mem: &GuestMemory, root: u32, dir: u32, id: &ResId) -> Result<Option<u32>, Fault> {
    let named = u32::from(mem.read_u16(dir + 12)?);
    let ids = u32::from(mem.read_u16(dir + 14)?);
    for i in 0..named + ids {
        let entry = dir + 16 + i * 8;
        let name = mem.read_u32(entry)?;
        let data = mem.read_u32(entry + 4)?;
        let matches = match id {
            ResId::Id(want) => name & 0x8000_0000 == 0 && name == *want,
            ResId::Name(want) => {
                if name & 0x8000_0000 == 0 {
                    false
                } else {
                    let s = root + (name & 0x7FFF_FFFF);
                    let len = u32::from(mem.read_u16(s)?);
                    let units: Vec<u16> =
                        (0..len).map(|k| mem.read_u16(s + 2 + k * 2)).collect::<Result<_, _>>()?;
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

/// Guest address of a mapped module's resource directory, if it has one.
fn resource_root(mem: &GuestMemory, base: u32) -> Result<Option<u32>, Fault> {
    let opt = base + mem.read_u32(base + 0x3c)? + 24;
    let directories = mem.read_u32(opt + 92)?;
    let rva = if directories > 2 { mem.read_u32(opt + 96 + 2 * 8)? } else { 0 };
    Ok((rva != 0).then_some(base + rva))
}

/// The data entry under a name entry: the entry itself when it is a leaf,
/// otherwise the first language below it.
fn first_language(mem: &GuestMemory, root: u32, entry: u32) -> Result<Option<u32>, Fault> {
    if entry & 0x8000_0000 == 0 {
        return Ok(Some(root + entry));
    }
    let dir = root + (entry & 0x7FFF_FFFF);
    let count = u32::from(mem.read_u16(dir + 12)?) + u32::from(mem.read_u16(dir + 14)?);
    if count == 0 {
        return Ok(None);
    }
    let leaf = mem.read_u32(dir + 16 + 4)?;
    Ok(Some(root + (leaf & 0x7FFF_FFFF)))
}

/// Guest address of the `IMAGE_RESOURCE_DATA_ENTRY` for (type, name).
fn find_resource(ctx: &mut Ctx, module: u32, name: u32, kind: u32, enc: Enc) -> Result<u32, Fault> {
    let Some(base) = module_base(ctx, module) else { return Ok(ctx.fail(ERROR_INVALID_HANDLE, 0)) };
    let mem = ctx.mem();
    let Some(root) = resource_root(mem, base)? else { return Ok(ctx.fail(ERROR_RESOURCE_DATA_NOT_FOUND, 0)) };
    let kind = res_id(mem, kind, enc)?;
    let name = res_id(mem, name, enc)?;
    let Some(types) = find_entry(mem, root, root, &kind)? else {
        return Ok(ctx.fail(ERROR_RESOURCE_TYPE_NOT_FOUND, 0));
    };
    let names_dir = root + (types & 0x7FFF_FFFF);
    let found = match find_entry(mem, root, names_dir, &name)? {
        Some(langs) => first_language(mem, root, langs)?,
        None => None,
    };
    Ok(found.unwrap_or_else(|| ctx.fail(ERROR_RESOURCE_NAME_NOT_FOUND, 0)))
}

fn find_resource_a(ctx: &mut Ctx, module: u32, name: u32, kind: u32) -> Result<u32, Fault> {
    find_resource(ctx, module, name, kind, Enc::A)
}

fn find_resource_w(ctx: &mut Ctx, module: u32, name: u32, kind: u32) -> Result<u32, Fault> {
    find_resource(ctx, module, name, kind, Enc::W)
}

/// Resources are already mapped; the global handle is their address.
fn load_resource(ctx: &mut Ctx, module: u32, resource: u32) -> Result<u32, Fault> {
    let Some(base) = module_base(ctx, module) else { return Ok(ctx.fail(ERROR_INVALID_HANDLE, 0)) };
    if resource == 0 {
        return Ok(ctx.fail(ERROR_INVALID_HANDLE, 0));
    }
    Ok(base + ctx.mem().read_u32(resource)?)
}

fn lock_resource(_ctx: &mut Ctx, handle: u32) -> u32 {
    handle
}

fn sizeof_resource(ctx: &mut Ctx, _module: u32, resource: u32) -> Result<u32, Fault> {
    if resource == 0 {
        return Ok(ctx.fail(ERROR_INVALID_HANDLE, 0));
    }
    ctx.mem().read_u32(resource + 4)
}

fn free_resource(_ctx: &mut Ctx, _handle: u32) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use crate::pe::{Export, Image, Section};
    use crate::win32::kernel32::{ERROR_INSUFFICIENT_BUFFER, ERROR_MOD_NOT_FOUND};
    use crate::win32::testing::TestEnv;

    /// Maps a synthetic executable and DLL that carry a resource directory.
    fn env_with_modules() -> TestEnv {
        let env = TestEnv::new();
        let mut data = vec![0u8; 0x3000];
        data[..2].copy_from_slice(b"MZ");
        data[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        data[0x80..0x84].copy_from_slice(b"PE\0\0");
        let opt = 0x80 + 24;
        data[opt + 92..opt + 96].copy_from_slice(&16u32.to_le_bytes());
        data[opt + 96 + 16..opt + 96 + 20].copy_from_slice(&0x2000u32.to_le_bytes());
        // Resource tree at 0x2000: type 10 -> name "BLOB" -> language 0 -> data.
        let put = |d: &mut Vec<u8>, at: usize, v: u32| d[at..at + 4].copy_from_slice(&v.to_le_bytes());
        let put16 = |d: &mut Vec<u8>, at: usize, v: u16| d[at..at + 2].copy_from_slice(&v.to_le_bytes());
        put16(&mut data, 0x2000 + 14, 1);
        put(&mut data, 0x2010, 10);
        put(&mut data, 0x2014, 0x8000_0000 | 0x18);
        put16(&mut data, 0x2018 + 12, 1);
        put(&mut data, 0x2028, 0x8000_0000 | 0x100);
        put(&mut data, 0x202c, 0x8000_0000 | 0x30);
        put16(&mut data, 0x2030 + 14, 1);
        put(&mut data, 0x2040, 0x409);
        put(&mut data, 0x2044, 0x50);
        put(&mut data, 0x2050, 0x2200);
        put(&mut data, 0x2054, 5);
        put16(&mut data, 0x2100, 4);
        for (i, c) in "Blob".encode_utf16().enumerate() {
            put16(&mut data, 0x2102 + i * 2, c);
        }
        data[0x2200..0x2205].copy_from_slice(b"hello");
        let section = Section { name: ".rsrc".into(), rva: 0x1000, virtual_size: 0x2000, raw_size: 0x2000, characteristics: 0x4000_0040 };
        let exe = Image {
            name: "Game.exe".into(),
            base: 0x3000_0000,
            size_of_image: 0x3000,
            entry: 0,
            is_dll: false,
            sections: vec![section.clone()],
            imports: vec![],
            exports: vec![],
            relocs: vec![],
            data: data.clone(),
        };
        let dll = Image {
            name: "Engine.dll".into(),
            base: 0x3100_0000,
            is_dll: true,
            exports: vec![Export { name: Some("Tick".into()), ordinal: 1, rva: 0x1234, forwarder: None }],
            ..exe.clone()
        };
        env.process
            .loader
            .write()
            .unwrap()
            .load_images(&env.process.mem, vec![(exe, "C:\\XIII\\System\\Game.exe".into()), (dll, "C:\\XIII\\System\\Engine.dll".into())])
            .unwrap();
        env
    }

    #[test]
    fn module_handles_and_names() {
        let mut env = env_with_modules();
        assert_eq!(env.call("kernel32", "GetModuleHandleA", &[0]), 0x3000_0000);
        let name = env.cstr("engine");
        assert_eq!(env.call("kernel32", "GetModuleHandleA", &[name]), 0x3100_0000);
        let name = env.wstr("C:\\somewhere\\ENGINE.DLL");
        assert_eq!(env.call("kernel32", "GetModuleHandleW", &[name]), 0x3100_0000);
        let k32 = env.cstr("KERNEL32.DLL");
        let k32_base = env.call("kernel32", "GetModuleHandleA", &[k32]);
        assert_ne!(k32_base, 0);
        let unknown = env.cstr("nothere.dll");
        assert_eq!(env.call("kernel32", "GetModuleHandleA", &[unknown]), 0);
        assert_eq!(env.last_error(), ERROR_MOD_NOT_FOUND);

        let buf = env.alloc(260);
        assert_eq!(env.call("kernel32", "GetModuleFileNameA", &[0, buf, 260]), 23);
        assert_eq!(env.read_cstr(buf), "C:\\XIII\\System\\Game.exe");
        assert_eq!(env.call("kernel32", "GetModuleFileNameA", &[0x3100_0000, buf, 8]), 8);
        assert_eq!(env.last_error(), ERROR_INSUFFICIENT_BUFFER);
        assert_eq!(env.read_cstr(buf), "C:\\XIII");
        let wbuf = env.alloc(520);
        assert_eq!(env.call("kernel32", "GetModuleFileNameW", &[0x3100_0000, wbuf, 260]), 25);
        assert_eq!(env.read_wstr(wbuf), "C:\\XIII\\System\\Engine.dll");
    }

    #[test]
    fn load_library_and_get_proc_address() {
        let mut env = env_with_modules();
        let engine = env.cstr("..\\System\\Engine.dll");
        assert_eq!(env.call("kernel32", "LoadLibraryA", &[engine]), 0x3100_0000);
        let engine_noext = env.wstr("Engine");
        assert_eq!(env.call("kernel32", "LoadLibraryW", &[engine_noext]), 0x3100_0000);
        let tick = env.cstr("Tick");
        assert_eq!(env.call("kernel32", "GetProcAddress", &[0x3100_0000, tick]), 0x3100_1234);
        assert_eq!(env.call("kernel32", "GetProcAddress", &[0x3100_0000, 1]), 0x3100_1234);
        let d3d = env.cstr("d3d8.dll");
        let d3d_base = env.call("kernel32", "LoadLibraryA", &[d3d]);
        assert_ne!(d3d_base, 0);
        let create = env.cstr("Direct3DCreate8");
        assert_ne!(env.call("kernel32", "GetProcAddress", &[d3d_base, create]), 0);
        let mute = env.cstr("DebugSetMute");
        assert_eq!(env.call("kernel32", "GetProcAddress", &[d3d_base, mute]), 0, "unimplemented host export");
        let k32 = env.cstr("kernel32");
        let k32_base = env.call("kernel32", "LoadLibraryA", &[k32]);
        let gtc = env.cstr("GetTickCount");
        let stub = env.call("kernel32", "GetProcAddress", &[k32_base, gtc]);
        assert!(env.process.host_fn_at(stub).is_some());
        assert_eq!(env.process.resolve_import("KERNEL32.dll", "GetTickCount"), Some(stub));
        let missing = env.cstr("missing.dll");
        assert_eq!(env.call("kernel32", "LoadLibraryA", &[missing]), 0);
        assert_eq!(env.call("kernel32", "FreeLibrary", &[0x3100_0000]), 1);
        assert_eq!(env.call("kernel32", "DisableThreadLibraryCalls", &[0x3100_0000]), 1);
    }

    #[test]
    fn resources() {
        let mut env = env_with_modules();
        let name = env.cstr("blob");
        let res = env.call("kernel32", "FindResourceA", &[0, name, 10]);
        assert_ne!(res, 0);
        let handle = env.call("kernel32", "LoadResource", &[0, res]);
        assert_eq!(env.call("kernel32", "LockResource", &[handle]), 0x3000_2200);
        assert_eq!(env.call("kernel32", "SizeofResource", &[0, res]), 5);
        assert_eq!(env.mem().read_bytes(handle, 5).unwrap(), b"hello");
        assert_eq!(env.call("kernel32", "FindResourceA", &[0, name, 3]), 0);
        let other = env.cstr("#7");
        assert_eq!(env.call("kernel32", "FindResourceA", &[0, other, 10]), 0);
    }
}
