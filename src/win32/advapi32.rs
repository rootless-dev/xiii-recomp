//! ADVAPI32: the registry (backed by `RegistryStore`), the user name and
//! token privileges.
//!
//! Registry functions return their Win32 error code instead of setting the
//! last error. Every change is saved to the registry file immediately.
//! Token privileges have no meaning on the host; adjusting them succeeds.

use super::abi::{Ctx, stdcall};
use super::handles::{CURRENT_PROCESS, Object};
use super::kernel32::{
    ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_HANDLE,
    ERROR_INVALID_PARAMETER, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, Enc,
};
use super::regstore::{REG_EXPAND_SZ, REG_MULTI_SZ, REG_SZ, Value, root_name};
use super::table::HostTable;
use super::text;
use crate::mem::Fault;
use std::sync::Arc;

const REG_CREATED_NEW_KEY: u32 = 1;
const REG_OPENED_EXISTING_KEY: u32 = 2;
const ERROR_NO_SUCH_PRIVILEGE: u32 = 1313;

pub fn register(t: &mut HostTable) {
    let a = "advapi32";
    t.add(a, "RegOpenKeyA", stdcall!(reg_open_key_a));
    t.add(a, "RegOpenKeyExA", stdcall!(reg_open_key_ex_a));
    t.add(a, "RegOpenKeyExW", stdcall!(reg_open_key_ex_w));
    t.add(a, "RegCreateKeyA", stdcall!(reg_create_key_a));
    t.add(a, "RegCreateKeyExA", stdcall!(reg_create_key_ex_a));
    t.add(a, "RegCreateKeyExW", stdcall!(reg_create_key_ex_w));
    t.add(a, "RegQueryValueExA", stdcall!(reg_query_value_ex_a));
    t.add(a, "RegQueryValueExW", stdcall!(reg_query_value_ex_w));
    t.add(a, "RegSetValueExA", stdcall!(reg_set_value_ex_a));
    t.add(a, "RegSetValueExW", stdcall!(reg_set_value_ex_w));
    t.add(a, "RegDeleteValueA", stdcall!(reg_delete_value_a));
    t.add(a, "RegDeleteKeyA", stdcall!(reg_delete_key_a));
    t.add(a, "RegEnumKeyExA", stdcall!(reg_enum_key_ex_a));
    t.add(a, "RegEnumValueA", stdcall!(reg_enum_value_a));
    t.add(a, "RegCloseKey", stdcall!(reg_close_key));
    t.add(a, "GetUserNameA", stdcall!(get_user_name_a));
    t.add(a, "OpenProcessToken", stdcall!(open_process_token));
    t.add(a, "LookupPrivilegeValueA", stdcall!(lookup_privilege_value_a));
    t.add(a, "AdjustTokenPrivileges", stdcall!(adjust_token_privileges));
}

/// Absolute path of an open key (predefined roots included).
fn key_path(ctx: &Ctx, hkey: u32) -> Option<String> {
    if let Some(root) = root_name(hkey) {
        return Some(root.to_string());
    }
    match ctx.process.handles.lock().unwrap().get(hkey) {
        Some(Object::Key(path)) => Some(path.to_string()),
        _ => None,
    }
}

fn subkey_path(base: &str, sub: Option<String>) -> String {
    match sub.as_deref().map(|s| s.trim_matches('\\')) {
        Some(s) if !s.is_empty() => format!("{base}\\{s}"),
        _ => base.to_string(),
    }
}

fn save(ctx: &Ctx) {
    if let Err(error) = ctx.process.registry.lock().unwrap().save() {
        eprintln!("xiii-recomp: saving the registry failed: {error}");
    }
}

fn open_key(ctx: &mut Ctx, hkey: u32, sub: u32, result: u32, enc: Enc) -> Result<u32, Fault> {
    let Some(base) = key_path(ctx, hkey) else { return Ok(ERROR_INVALID_HANDLE) };
    if result == 0 {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    let path = subkey_path(&base, enc.read_opt(ctx.mem(), sub)?);
    let canonical = ctx.process.registry.lock().unwrap().canonical(&path);
    let Some(canonical) = canonical else { return Ok(ERROR_FILE_NOT_FOUND) };
    let handle = ctx.process.handles.lock().unwrap().insert(Object::Key(Arc::new(canonical)));
    ctx.mem().write_u32(result, handle)?;
    Ok(ERROR_SUCCESS)
}

fn reg_open_key_a(ctx: &mut Ctx, hkey: u32, sub: u32, result: u32) -> Result<u32, Fault> {
    open_key(ctx, hkey, sub, result, Enc::A)
}

fn reg_open_key_ex_a(ctx: &mut Ctx, hkey: u32, sub: u32, _options: u32, _sam: u32, result: u32) -> Result<u32, Fault> {
    open_key(ctx, hkey, sub, result, Enc::A)
}

fn reg_open_key_ex_w(ctx: &mut Ctx, hkey: u32, sub: u32, _options: u32, _sam: u32, result: u32) -> Result<u32, Fault> {
    open_key(ctx, hkey, sub, result, Enc::W)
}

fn create_key(ctx: &mut Ctx, hkey: u32, sub: u32, result: u32, disposition: u32, enc: Enc) -> Result<u32, Fault> {
    let Some(base) = key_path(ctx, hkey) else { return Ok(ERROR_INVALID_HANDLE) };
    if result == 0 {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    let path = subkey_path(&base, enc.read_opt(ctx.mem(), sub)?);
    let (created, canonical) = {
        let mut registry = ctx.process.registry.lock().unwrap();
        let created = registry.create_key(&path);
        (created, registry.canonical(&path).unwrap_or(path))
    };
    if created {
        save(ctx);
    }
    let handle = ctx.process.handles.lock().unwrap().insert(Object::Key(Arc::new(canonical)));
    ctx.mem().write_u32(result, handle)?;
    if disposition != 0 {
        ctx.mem().write_u32(disposition, if created { REG_CREATED_NEW_KEY } else { REG_OPENED_EXISTING_KEY })?;
    }
    Ok(ERROR_SUCCESS)
}

fn reg_create_key_a(ctx: &mut Ctx, hkey: u32, sub: u32, result: u32) -> Result<u32, Fault> {
    create_key(ctx, hkey, sub, result, 0, Enc::A)
}

#[allow(clippy::too_many_arguments)]
fn reg_create_key_ex_a(
    ctx: &mut Ctx,
    hkey: u32,
    sub: u32,
    _reserved: u32,
    _class: u32,
    _options: u32,
    _sam: u32,
    _security: u32,
    result: u32,
    disposition: u32,
) -> Result<u32, Fault> {
    create_key(ctx, hkey, sub, result, disposition, Enc::A)
}

#[allow(clippy::too_many_arguments)]
fn reg_create_key_ex_w(
    ctx: &mut Ctx,
    hkey: u32,
    sub: u32,
    _reserved: u32,
    _class: u32,
    _options: u32,
    _sam: u32,
    _security: u32,
    result: u32,
    disposition: u32,
) -> Result<u32, Fault> {
    create_key(ctx, hkey, sub, result, disposition, Enc::W)
}

fn is_string(kind: u32) -> bool {
    matches!(kind, REG_SZ | REG_EXPAND_SZ | REG_MULTI_SZ)
}

/// Stored UTF-16 string data as the ANSI API returns it.
fn to_ansi(data: &[u8]) -> Vec<u8> {
    let units: Vec<u16> = data.as_chunks::<2>().0.iter().map(|&pair| u16::from_le_bytes(pair)).collect();
    text::encode(text::CP_ACP, &units, b'?').0
}

fn from_ansi(data: &[u8]) -> Vec<u8> {
    text::decode(text::CP_ACP, data).into_iter().flat_map(u16::to_le_bytes).collect()
}

#[allow(clippy::too_many_arguments)]
fn query_value(ctx: &mut Ctx, hkey: u32, name: u32, kind: u32, data: u32, size: u32, enc: Enc) -> Result<u32, Fault> {
    let Some(path) = key_path(ctx, hkey) else { return Ok(ERROR_INVALID_HANDLE) };
    if data != 0 && size == 0 {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    let name = enc.read_opt(ctx.mem(), name)?.unwrap_or_default();
    let value = ctx.process.registry.lock().unwrap().value(&path, &name).cloned();
    let Some(value) = value else { return Ok(ERROR_FILE_NOT_FOUND) };
    let bytes = if enc == Enc::A && is_string(value.kind) { to_ansi(&value.data) } else { value.data };
    if kind != 0 {
        ctx.mem().write_u32(kind, value.kind)?;
    }
    if size == 0 {
        return Ok(ERROR_SUCCESS);
    }
    let capacity = ctx.mem().read_u32(size)?;
    ctx.mem().write_u32(size, bytes.len() as u32)?;
    if data == 0 {
        return Ok(ERROR_SUCCESS);
    }
    if capacity < bytes.len() as u32 {
        return Ok(ERROR_MORE_DATA);
    }
    ctx.mem().write_bytes(data, &bytes)?;
    Ok(ERROR_SUCCESS)
}

#[allow(clippy::too_many_arguments)]
fn reg_query_value_ex_a(ctx: &mut Ctx, hkey: u32, name: u32, _reserved: u32, kind: u32, data: u32, size: u32) -> Result<u32, Fault> {
    query_value(ctx, hkey, name, kind, data, size, Enc::A)
}

#[allow(clippy::too_many_arguments)]
fn reg_query_value_ex_w(ctx: &mut Ctx, hkey: u32, name: u32, _reserved: u32, kind: u32, data: u32, size: u32) -> Result<u32, Fault> {
    query_value(ctx, hkey, name, kind, data, size, Enc::W)
}

#[allow(clippy::too_many_arguments)]
fn set_value(ctx: &mut Ctx, hkey: u32, name: u32, kind: u32, data: u32, size: u32, enc: Enc) -> Result<u32, Fault> {
    let Some(path) = key_path(ctx, hkey) else { return Ok(ERROR_INVALID_HANDLE) };
    let name = enc.read_opt(ctx.mem(), name)?.unwrap_or_default();
    let raw = ctx.mem().read_bytes(data, size)?;
    let mut stored = if enc == Enc::A && is_string(kind) { from_ansi(&raw) } else { raw };
    if is_string(kind) && !stored.ends_with(&[0, 0]) {
        stored.extend_from_slice(&[0, 0]);
    }
    let ok = ctx.process.registry.lock().unwrap().set_value(&path, Value { name, kind, data: stored });
    if !ok {
        return Ok(ERROR_FILE_NOT_FOUND);
    }
    save(ctx);
    Ok(ERROR_SUCCESS)
}

#[allow(clippy::too_many_arguments)]
fn reg_set_value_ex_a(ctx: &mut Ctx, hkey: u32, name: u32, _reserved: u32, kind: u32, data: u32, size: u32) -> Result<u32, Fault> {
    set_value(ctx, hkey, name, kind, data, size, Enc::A)
}

#[allow(clippy::too_many_arguments)]
fn reg_set_value_ex_w(ctx: &mut Ctx, hkey: u32, name: u32, _reserved: u32, kind: u32, data: u32, size: u32) -> Result<u32, Fault> {
    set_value(ctx, hkey, name, kind, data, size, Enc::W)
}

fn reg_delete_value_a(ctx: &mut Ctx, hkey: u32, name: u32) -> Result<u32, Fault> {
    let Some(path) = key_path(ctx, hkey) else { return Ok(ERROR_INVALID_HANDLE) };
    let name = Enc::A.read_opt(ctx.mem(), name)?.unwrap_or_default();
    if !ctx.process.registry.lock().unwrap().delete_value(&path, &name) {
        return Ok(ERROR_FILE_NOT_FOUND);
    }
    save(ctx);
    Ok(ERROR_SUCCESS)
}

fn reg_delete_key_a(ctx: &mut Ctx, hkey: u32, sub: u32) -> Result<u32, Fault> {
    let Some(base) = key_path(ctx, hkey) else { return Ok(ERROR_INVALID_HANDLE) };
    let path = subkey_path(&base, Enc::A.read_opt(ctx.mem(), sub)?);
    let mut registry = ctx.process.registry.lock().unwrap();
    if !registry.key_exists(&path) {
        return Ok(ERROR_FILE_NOT_FOUND);
    }
    if !registry.delete_key(&path) {
        return Ok(ERROR_ACCESS_DENIED);
    }
    drop(registry);
    save(ctx);
    Ok(ERROR_SUCCESS)
}

/// Copies a name into a buffer whose capacity (in characters, terminator
/// included) is at `count`; stores the length without terminator.
fn put_name(ctx: &Ctx, buf: u32, count: u32, name: &str) -> Result<u32, Fault> {
    let capacity = ctx.mem().read_u32(count)?;
    let len = Enc::A.len(name);
    if len >= capacity {
        return Ok(ERROR_MORE_DATA);
    }
    Enc::A.write(ctx.mem(), buf, name)?;
    ctx.mem().write_u32(count, len)?;
    Ok(ERROR_SUCCESS)
}

#[allow(clippy::too_many_arguments)]
fn reg_enum_key_ex_a(
    ctx: &mut Ctx,
    hkey: u32,
    index: u32,
    name: u32,
    name_len: u32,
    _reserved: u32,
    class: u32,
    class_len: u32,
    last_write: u32,
) -> Result<u32, Fault> {
    let Some(path) = key_path(ctx, hkey) else { return Ok(ERROR_INVALID_HANDLE) };
    let sub = ctx.process.registry.lock().unwrap().subkey_name(&path, index as usize).map(str::to_string);
    let Some(sub) = sub else { return Ok(ERROR_NO_MORE_ITEMS) };
    let status = put_name(ctx, name, name_len, &sub)?;
    if status != ERROR_SUCCESS {
        return Ok(status);
    }
    if class != 0 && class_len != 0 {
        put_name(ctx, class, class_len, "")?;
    }
    if last_write != 0 {
        ctx.mem().write_u64(last_write, super::kernel32::now_file_time())?;
    }
    Ok(ERROR_SUCCESS)
}

#[allow(clippy::too_many_arguments)]
fn reg_enum_value_a(
    ctx: &mut Ctx,
    hkey: u32,
    index: u32,
    name: u32,
    name_len: u32,
    _reserved: u32,
    kind: u32,
    data: u32,
    size: u32,
) -> Result<u32, Fault> {
    let Some(path) = key_path(ctx, hkey) else { return Ok(ERROR_INVALID_HANDLE) };
    let value = ctx.process.registry.lock().unwrap().value_at(&path, index as usize).cloned();
    let Some(value) = value else { return Ok(ERROR_NO_MORE_ITEMS) };
    let status = put_name(ctx, name, name_len, &value.name)?;
    if status != ERROR_SUCCESS {
        return Ok(status);
    }
    if kind != 0 {
        ctx.mem().write_u32(kind, value.kind)?;
    }
    if size != 0 {
        let bytes = if is_string(value.kind) { to_ansi(&value.data) } else { value.data };
        let capacity = ctx.mem().read_u32(size)?;
        ctx.mem().write_u32(size, bytes.len() as u32)?;
        if data != 0 {
            if capacity < bytes.len() as u32 {
                return Ok(ERROR_MORE_DATA);
            }
            ctx.mem().write_bytes(data, &bytes)?;
        }
    }
    Ok(ERROR_SUCCESS)
}

fn reg_close_key(ctx: &mut Ctx, hkey: u32) -> u32 {
    if root_name(hkey).is_some() {
        return ERROR_SUCCESS;
    }
    let mut handles = ctx.process.handles.lock().unwrap();
    match handles.get(hkey) {
        Some(Object::Key(_)) => {
            handles.remove(hkey);
            ERROR_SUCCESS
        }
        _ => ERROR_INVALID_HANDLE,
    }
}

fn get_user_name_a(ctx: &mut Ctx, buf: u32, size: u32) -> Result<bool, Fault> {
    let user = {
        let env = ctx.process.env.lock().unwrap();
        env.iter().find(|(k, _)| k.eq_ignore_ascii_case("USERNAME")).map(|(_, v)| v.clone())
    }
    .unwrap_or_else(|| "Player".into());
    let needed = Enc::A.len(&user) + 1;
    let capacity = ctx.mem().read_u32(size)?;
    ctx.mem().write_u32(size, needed)?;
    if capacity < needed {
        return Ok(ctx.fail(ERROR_INSUFFICIENT_BUFFER, false));
    }
    Enc::A.write(ctx.mem(), buf, &user)?;
    Ok(true)
}

fn open_process_token(ctx: &mut Ctx, process: u32, _access: u32, token: u32) -> Result<bool, Fault> {
    if process != CURRENT_PROCESS {
        return Ok(ctx.fail(ERROR_INVALID_HANDLE, false));
    }
    let handle = ctx.process.handles.lock().unwrap().insert(Object::Process);
    ctx.mem().write_u32(token, handle)?;
    Ok(true)
}

const PRIVILEGES: &[(&str, u32)] = &[
    ("SeLockMemoryPrivilege", 4),
    ("SeIncreaseQuotaPrivilege", 5),
    ("SeSystemtimePrivilege", 12),
    ("SeIncreaseBasePriorityPrivilege", 14),
    ("SeShutdownPrivilege", 19),
    ("SeDebugPrivilege", 20),
];

fn lookup_privilege_value_a(ctx: &mut Ctx, _system: u32, name: u32, luid: u32) -> Result<bool, Fault> {
    let name = Enc::A.read(ctx.mem(), name)?;
    match PRIVILEGES.iter().find(|(n, _)| n.eq_ignore_ascii_case(&name)) {
        Some(&(_, value)) => {
            ctx.mem().write_u64(luid, u64::from(value))?;
            Ok(true)
        }
        None => Ok(ctx.fail(ERROR_NO_SUCH_PRIVILEGE, false)),
    }
}

#[allow(clippy::too_many_arguments)]
fn adjust_token_privileges(
    ctx: &mut Ctx,
    _token: u32,
    _disable_all: u32,
    _new_state: u32,
    _length: u32,
    previous: u32,
    return_length: u32,
) -> Result<bool, Fault> {
    if previous != 0 && return_length != 0 {
        ctx.mem().write_u32(previous, 0)?;
        ctx.mem().write_u32(return_length, 4)?;
    }
    ctx.set_last_error(ERROR_SUCCESS);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use crate::win32::kernel32::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS};
    use crate::win32::regstore::{REG_DWORD, REG_SZ};
    use crate::win32::testing::{TempDir, TestEnv};

    const HKLM: u32 = 0x8000_0002;

    #[test]
    fn registry_round_trip_and_persistence() {
        let store = TempDir::new("regfile");
        let file = store.path().join("registry.txt");
        let path = file.clone();
        let mut env = TestEnv::with_config(move |c| c.registry_file = Some(path));
        let sub = env.cstr("Software\\Ubisoft\\XIII");
        let key = env.alloc(4);
        assert_eq!(env.call("advapi32", "RegOpenKeyExA", &[HKLM, sub, 0, 0x20019, key]), ERROR_FILE_NOT_FOUND);
        let disposition = env.alloc(4);
        assert_eq!(env.call("advapi32", "RegCreateKeyExA", &[HKLM, sub, 0, 0, 0, 0xF003F, 0, key, disposition]), 0);
        assert_eq!(env.u32_at(disposition), 1);
        let h = env.u32_at(key);
        let name = env.cstr("Language");
        let value = env.cstr("Fran\u{e7}ais");
        assert_eq!(env.call("advapi32", "RegSetValueExA", &[h, name, 0, REG_SZ, value, 9]), 0);
        let dword_name = env.cstr("Version");
        let dword = env.alloc(4);
        env.mem().write_u32(dword, 0x0103).unwrap();
        assert_eq!(env.call("advapi32", "RegSetValueExA", &[h, dword_name, 0, REG_DWORD, dword, 4]), 0);
        assert_eq!(env.call("advapi32", "RegCloseKey", &[h]), 0);
        assert_eq!(env.call("advapi32", "RegCloseKey", &[h]), 6);

        let lower = env.cstr("software\\UBISOFT\\xiii");
        assert_eq!(env.call("advapi32", "RegOpenKeyA", &[HKLM, lower, key]), 0);
        let h = env.u32_at(key);
        let kind = env.alloc(4);
        let size = env.alloc(4);
        let buf = env.alloc(64);
        env.mem().write_u32(size, 0).unwrap();
        assert_eq!(env.call("advapi32", "RegQueryValueExA", &[h, name, 0, kind, 0, size]), 0);
        assert_eq!(env.u32_at(size), 9);
        env.mem().write_u32(size, 4).unwrap();
        assert_eq!(env.call("advapi32", "RegQueryValueExA", &[h, name, 0, kind, buf, size]), ERROR_MORE_DATA);
        env.mem().write_u32(size, 64).unwrap();
        assert_eq!(env.call("advapi32", "RegQueryValueExA", &[h, name, 0, kind, buf, size]), 0);
        assert_eq!((env.u32_at(kind), env.u32_at(size)), (REG_SZ, 9));
        assert_eq!(env.read_cstr(buf), "Fran\u{e7}ais");
        let wname = env.wstr("language");
        env.mem().write_u32(size, 64).unwrap();
        assert_eq!(env.call("advapi32", "RegQueryValueExW", &[h, wname, 0, kind, buf, size]), 0);
        assert_eq!(env.u32_at(size), 18);
        assert_eq!(env.read_wstr(buf), "Fran\u{e7}ais");

        let index_name = env.alloc(32);
        let index_len = env.alloc(4);
        env.mem().write_u32(index_len, 32).unwrap();
        env.mem().write_u32(size, 64).unwrap();
        assert_eq!(env.call("advapi32", "RegEnumValueA", &[h, 1, index_name, index_len, 0, kind, buf, size]), 0);
        assert_eq!(env.read_cstr(index_name), "Version");
        assert_eq!(env.u32_at(buf), 0x0103);
        env.mem().write_u32(index_len, 32).unwrap();
        assert_eq!(env.call("advapi32", "RegEnumValueA", &[h, 2, index_name, index_len, 0, 0, 0, 0]), ERROR_NO_MORE_ITEMS);
        assert_eq!(env.call("advapi32", "RegDeleteValueA", &[h, dword_name]), 0);
        assert_eq!(env.call("advapi32", "RegDeleteValueA", &[h, dword_name]), ERROR_FILE_NOT_FOUND);

        let ubisoft = env.cstr("Software\\Ubisoft");
        assert_eq!(env.call("advapi32", "RegOpenKeyA", &[HKLM, ubisoft, key]), 0);
        let parent = env.u32_at(key);
        env.mem().write_u32(index_len, 32).unwrap();
        assert_eq!(env.call("advapi32", "RegEnumKeyExA", &[parent, 0, index_name, index_len, 0, 0, 0, 0]), 0);
        assert_eq!(env.read_cstr(index_name), "XIII");
        assert_eq!(env.u32_at(index_len), 4);
        drop(env);

        // A new process sees the saved registry.
        let path = file.clone();
        let mut env = TestEnv::with_config(move |c| c.registry_file = Some(path));
        let sub = env.cstr("SOFTWARE\\Ubisoft\\XIII");
        let key = env.alloc(4);
        assert_eq!(env.call("advapi32", "RegOpenKeyExA", &[HKLM, sub, 0, 0x20019, key]), 0);
        let name = env.cstr("Language");
        let size = env.alloc(4);
        let buf = env.alloc(64);
        env.mem().write_u32(size, 64).unwrap();
        assert_eq!(env.call("advapi32", "RegQueryValueExA", &[env.u32_at(key), name, 0, 0, buf, size]), 0);
        assert_eq!(env.read_cstr(buf), "Fran\u{e7}ais");
        let xiii = env.cstr("Software\\Ubisoft\\XIII");
        assert_eq!(env.call("advapi32", "RegDeleteKeyA", &[HKLM, xiii]), 0);
        assert_eq!(env.call("advapi32", "RegOpenKeyA", &[HKLM, xiii, key]), ERROR_FILE_NOT_FOUND);
    }

    #[test]
    fn wide_registry_calls() {
        let mut env = TestEnv::new();
        let key = env.alloc(4);
        let sub = env.cstr("Software\\Narrow");
        assert_eq!(env.call("advapi32", "RegCreateKeyA", &[0x8000_0001, sub, key]), 0);
        let wsub = env.wstr("Software\\Wide");
        assert_eq!(env.call("advapi32", "RegCreateKeyExW", &[0x8000_0001, wsub, 0, 0, 0, 0, 0, key, 0]), 0);
        let h = env.u32_at(key);
        let name = env.wstr("Name");
        let data = env.wstr("\u{e9}t\u{e9}");
        assert_eq!(env.call("advapi32", "RegSetValueExW", &[h, name, 0, REG_SZ, data, 8]), 0);
        assert_eq!(env.call("advapi32", "RegOpenKeyExW", &[0x8000_0001, wsub, 0, 0, key]), 0);
        let size = env.alloc(4);
        let buf = env.alloc(16);
        env.mem().write_u32(size, 16).unwrap();
        let aname = env.cstr("name");
        assert_eq!(env.call("advapi32", "RegQueryValueExA", &[env.u32_at(key), aname, 0, 0, buf, size]), 0);
        assert_eq!(env.mem().read_bytes(buf, 4).unwrap(), b"\xe9t\xe9\0");
    }

    #[test]
    fn user_and_privileges() {
        let mut env = TestEnv::new();
        let buf = env.alloc(32);
        let size = env.alloc(4);
        env.mem().write_u32(size, 32).unwrap();
        assert_eq!(env.call("advapi32", "GetUserNameA", &[buf, size]), 1);
        assert_eq!(env.read_cstr(buf), "Player");
        assert_eq!(env.u32_at(size), 7);
        env.mem().write_u32(size, 3).unwrap();
        assert_eq!(env.call("advapi32", "GetUserNameA", &[buf, size]), 0);
        let token = env.alloc(4);
        assert_eq!(env.call("advapi32", "OpenProcessToken", &[0xFFFF_FFFF, 0x28, token]), 1);
        let luid = env.alloc(8);
        let name = env.cstr("SeShutdownPrivilege");
        assert_eq!(env.call("advapi32", "LookupPrivilegeValueA", &[0, name, luid]), 1);
        assert_eq!(env.u32_at(luid), 19);
        assert_eq!(env.call("advapi32", "AdjustTokenPrivileges", &[env.u32_at(token), 0, 0, 0, 0, 0]), 1);
        assert_eq!(env.last_error(), 0);
    }
}
