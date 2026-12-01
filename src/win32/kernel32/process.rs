//! Process-level information: command line, environment, version,
//! start-up info, errors, debug output, exit.

use std::sync::atomic::Ordering;

use super::{Enc, ERROR_ENVVAR_NOT_FOUND, ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, copy_out, put_u32, write_u32s};
use crate::mem::Fault;
use crate::win32::abi::{Ctx, stdcall};
use crate::win32::handles::CURRENT_PROCESS;
use crate::win32::table::HostTable;
use crate::win32::thread::{NUMBER_OF_PROCESSORS, OS_BUILD, OS_MAJOR, OS_MINOR, PROCESS_ID};

const STILL_ACTIVE: u32 = 259;
const ERROR_BUFFER_OVERFLOW: u32 = 111;
const FORMAT_MESSAGE_ALLOCATE_BUFFER: u32 = 0x100;
const FORMAT_MESSAGE_IGNORE_INSERTS: u32 = 0x200;
const FORMAT_MESSAGE_FROM_STRING: u32 = 0x400;
const FORMAT_MESSAGE_FROM_SYSTEM: u32 = 0x1000;

pub fn register(t: &mut HostTable) {
    let k = "kernel32";
    t.add(k, "GetCommandLineA", stdcall!(get_command_line_a));
    t.add(k, "GetCommandLineW", stdcall!(get_command_line_w));
    t.add(k, "GetEnvironmentStrings", stdcall!(get_environment_strings_a));
    t.add(k, "GetEnvironmentStringsA", stdcall!(get_environment_strings_a));
    t.add(k, "GetEnvironmentStringsW", stdcall!(get_environment_strings_w));
    t.add(k, "FreeEnvironmentStringsA", stdcall!(free_environment_strings));
    t.add(k, "FreeEnvironmentStringsW", stdcall!(free_environment_strings));
    t.add(k, "GetEnvironmentVariableA", stdcall!(get_environment_variable_a));
    t.add(k, "GetEnvironmentVariableW", stdcall!(get_environment_variable_w));
    t.add(k, "SetEnvironmentVariableA", stdcall!(set_environment_variable_a));
    t.add(k, "SetEnvironmentVariableW", stdcall!(set_environment_variable_w));
    t.add(k, "ExpandEnvironmentStringsA", stdcall!(expand_environment_strings_a));
    t.add(k, "GetStartupInfoA", stdcall!(get_startup_info));
    t.add(k, "GetStartupInfoW", stdcall!(get_startup_info));
    t.add(k, "GetVersion", stdcall!(get_version));
    t.add(k, "GetVersionExA", stdcall!(get_version_ex_a));
    t.add(k, "GetVersionExW", stdcall!(get_version_ex_w));
    t.add(k, "GetSystemInfo", stdcall!(get_system_info));
    t.add(k, "IsProcessorFeaturePresent", stdcall!(is_processor_feature_present));
    t.add(k, "ExitProcess", stdcall!(exit_process));
    t.add(k, "TerminateProcess", stdcall!(terminate_process));
    t.add(k, "GetCurrentProcess", stdcall!(get_current_process));
    t.add(k, "GetCurrentProcessId", stdcall!(get_current_process_id));
    t.add(k, "GetExitCodeProcess", stdcall!(get_exit_code_process));
    t.add(k, "CreateProcessA", stdcall!(create_process));
    t.add(k, "CreateProcessW", stdcall!(create_process));
    t.add(k, "SetErrorMode", stdcall!(set_error_mode));
    t.add(k, "SetHandleCount", stdcall!(set_handle_count));
    t.add(k, "GetLastError", stdcall!(get_last_error));
    t.add(k, "SetLastError", stdcall!(set_last_error));
    t.add(k, "OutputDebugStringA", stdcall!(output_debug_string_a));
    t.add(k, "OutputDebugStringW", stdcall!(output_debug_string_w));
    t.add(k, "SetUnhandledExceptionFilter", stdcall!(set_unhandled_exception_filter));
    t.add(k, "UnhandledExceptionFilter", stdcall!(unhandled_exception_filter));
    t.add(k, "SetConsoleCtrlHandler", stdcall!(set_console_ctrl_handler));
    t.add(k, "Beep", stdcall!(beep));
    t.add(k, "GetComputerNameA", stdcall!(get_computer_name_a));
    t.add(k, "GetWindowsDirectoryA", stdcall!(get_windows_directory_a));
    t.add(k, "GetSystemDirectoryA", stdcall!(get_system_directory_a));
    t.add(k, "GetProcessWorkingSetSize", stdcall!(get_process_working_set_size));
    t.add(k, "FormatMessageA", stdcall!(format_message_a));
}

fn get_command_line_a(ctx: &mut Ctx) -> u32 {
    ctx.process.command_line_a
}

fn get_command_line_w(ctx: &mut Ctx) -> u32 {
    ctx.process.command_line_w
}

/// Allocates the `k=v\0...\0\0` block on the process heap.
fn environment_block(ctx: &mut Ctx, enc: Enc) -> Result<u32, Fault> {
    let mut bytes = Vec::new();
    for (key, value) in ctx.process.env.lock().unwrap().iter() {
        bytes.extend(enc.encode(&format!("{key}={value}")));
        bytes.extend(std::iter::repeat_n(0, enc.unit() as usize));
    }
    bytes.extend(std::iter::repeat_n(0, enc.unit() as usize));
    let mut heaps = ctx.process.heaps.lock().unwrap();
    let heap = heaps.get_mut(ctx.process.process_heap).expect("process heap");
    let Some(addr) = heap.alloc(ctx.mem(), bytes.len() as u32, 0) else { return Ok(0) };
    drop(heaps);
    ctx.mem().write_bytes(addr, &bytes)?;
    Ok(addr)
}

fn get_environment_strings_a(ctx: &mut Ctx) -> Result<u32, Fault> {
    environment_block(ctx, Enc::A)
}

fn get_environment_strings_w(ctx: &mut Ctx) -> Result<u32, Fault> {
    environment_block(ctx, Enc::W)
}

fn free_environment_strings(ctx: &mut Ctx, block: u32) -> bool {
    let mut heaps = ctx.process.heaps.lock().unwrap();
    let freed = heaps.get_mut(ctx.process.process_heap).is_some_and(|h| h.free(ctx.mem(), block));
    drop(heaps);
    freed || ctx.fail(ERROR_INVALID_PARAMETER, false)
}

fn env_lookup(ctx: &Ctx, name: &str) -> Option<String> {
    let env = ctx.process.env.lock().unwrap();
    env.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone())
}

fn get_environment_variable(ctx: &mut Ctx, name: u32, buf: u32, size: u32, enc: Enc) -> Result<u32, Fault> {
    let name = enc.read(ctx.mem(), name)?;
    match env_lookup(ctx, &name) {
        Some(value) => copy_out(ctx.mem(), enc, buf, size, &value),
        None => Ok(ctx.fail(ERROR_ENVVAR_NOT_FOUND, 0)),
    }
}

fn get_environment_variable_a(ctx: &mut Ctx, name: u32, buf: u32, size: u32) -> Result<u32, Fault> {
    get_environment_variable(ctx, name, buf, size, Enc::A)
}

fn get_environment_variable_w(ctx: &mut Ctx, name: u32, buf: u32, size: u32) -> Result<u32, Fault> {
    get_environment_variable(ctx, name, buf, size, Enc::W)
}

fn set_environment_variable(ctx: &mut Ctx, name: u32, value: u32, enc: Enc) -> Result<bool, Fault> {
    let name = enc.read(ctx.mem(), name)?;
    if name.is_empty() || name.contains('=') {
        return Ok(ctx.fail(ERROR_INVALID_PARAMETER, false));
    }
    let value = enc.read_opt(ctx.mem(), value)?;
    let mut env = ctx.process.env.lock().unwrap();
    let existing = env.iter().position(|(k, _)| k.eq_ignore_ascii_case(&name));
    match (existing, value) {
        (Some(i), Some(v)) => env[i].1 = v,
        (Some(i), None) => {
            env.remove(i);
        }
        (None, Some(v)) => env.push((name, v)),
        (None, None) => {}
    }
    Ok(true)
}

fn set_environment_variable_a(ctx: &mut Ctx, name: u32, value: u32) -> Result<bool, Fault> {
    set_environment_variable(ctx, name, value, Enc::A)
}

fn set_environment_variable_w(ctx: &mut Ctx, name: u32, value: u32) -> Result<bool, Fault> {
    set_environment_variable(ctx, name, value, Enc::W)
}

/// Returns the characters needed including the terminator; writes when
/// they fit.
fn expand_environment_strings_a(ctx: &mut Ctx, src: u32, dst: u32, size: u32) -> Result<u32, Fault> {
    let source = Enc::A.read(ctx.mem(), src)?;
    let mut out = String::new();
    let mut rest = source.as_str();
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('%') {
            Some(end) => {
                let name = &after[..end];
                match env_lookup(ctx, name) {
                    Some(value) => out.push_str(&value),
                    None => out.push_str(&format!("%{name}%")),
                }
                rest = &after[end + 1..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    let needed = Enc::A.len(&out) + 1;
    if needed <= size && dst != 0 {
        Enc::A.write(ctx.mem(), dst, &out)?;
    }
    Ok(needed)
}

/// Fills a `STARTUPINFO` (68 bytes): nothing set but the size.
fn get_startup_info(ctx: &mut Ctx, info: u32) -> Result<(), Fault> {
    ctx.mem().fill(info, 68, 0)?;
    ctx.mem().write_u32(info, 68)
}

fn get_version(_ctx: &mut Ctx) -> u32 {
    OS_BUILD << 16 | OS_MINOR << 8 | OS_MAJOR
}

fn get_version_ex(ctx: &mut Ctx, info: u32, enc: Enc) -> Result<bool, Fault> {
    let size = ctx.mem().read_u32(info)?;
    let (base, ex) = match enc {
        Enc::A => (148, 156),
        Enc::W => (276, 284),
    };
    if size != base && size != ex {
        return Ok(ctx.fail(ERROR_INVALID_PARAMETER, false));
    }
    ctx.mem().fill(info + 4, size - 4, 0)?;
    write_u32s(ctx.mem(), info + 4, &[OS_MAJOR, OS_MINOR, OS_BUILD, 2])?;
    enc.write(ctx.mem(), info + 20, "Service Pack 2")?;
    if size == ex {
        // wServicePackMajor = 2, wProductType = VER_NT_WORKSTATION.
        ctx.mem().write_u16(info + base, 2)?;
        ctx.mem().write_u8(info + base + 6, 1)?;
    }
    Ok(true)
}

fn get_version_ex_a(ctx: &mut Ctx, info: u32) -> Result<bool, Fault> {
    get_version_ex(ctx, info, Enc::A)
}

fn get_version_ex_w(ctx: &mut Ctx, info: u32) -> Result<bool, Fault> {
    get_version_ex(ctx, info, Enc::W)
}

/// Fills a `SYSTEM_INFO` (36 bytes) for one Pentium-class processor.
fn get_system_info(ctx: &mut Ctx, info: u32) -> Result<(), Fault> {
    write_u32s(
        ctx.mem(),
        info,
        &[0, 0x1000, crate::mem::USER_MIN, 0x7FFE_FFFF, 1, NUMBER_OF_PROCESSORS, 586, 0x1_0000],
    )?;
    ctx.mem().write_u16(info + 32, 6)?;
    ctx.mem().write_u16(info + 34, 0x0806)
}

/// Features the recompiler handles: CMPXCHG8B, MMX, SSE and RDTSC. SSE2 and
/// 3DNow! are reported absent so that the game keeps to the older paths.
fn is_processor_feature_present(_ctx: &mut Ctx, feature: u32) -> bool {
    matches!(feature, 2 | 3 | 6 | 8)
}

fn exit_process(ctx: &mut Ctx, code: u32) {
    ctx.process.exit(code)
}

fn terminate_process(ctx: &mut Ctx, process: u32, code: u32) -> bool {
    if process == CURRENT_PROCESS {
        ctx.process.exit(code)
    }
    ctx.fail(ERROR_INVALID_HANDLE, false)
}

fn get_current_process(_ctx: &mut Ctx) -> u32 {
    CURRENT_PROCESS
}

fn get_current_process_id(_ctx: &mut Ctx) -> u32 {
    PROCESS_ID
}

fn get_exit_code_process(ctx: &mut Ctx, process: u32, code: u32) -> Result<bool, Fault> {
    if process != CURRENT_PROCESS {
        return Ok(ctx.fail(ERROR_INVALID_HANDLE, false));
    }
    ctx.mem().write_u32(code, STILL_ACTIVE)?;
    Ok(true)
}

/// Starting other Windows programs is not possible; report access denied.
#[allow(clippy::too_many_arguments)]
fn create_process(
    ctx: &mut Ctx,
    _app: u32,
    _cmd: u32,
    _psa: u32,
    _tsa: u32,
    _inherit: u32,
    _flags: u32,
    _env: u32,
    _cwd: u32,
    _startup: u32,
    _info: u32,
) -> bool {
    ctx.fail(super::ERROR_ACCESS_DENIED, false)
}

fn set_error_mode(ctx: &mut Ctx, mode: u32) -> u32 {
    ctx.process.error_mode.swap(mode, Ordering::Relaxed)
}

fn set_handle_count(_ctx: &mut Ctx, count: u32) -> u32 {
    count
}

fn get_last_error(ctx: &mut Ctx) -> u32 {
    ctx.last_error()
}

fn set_last_error(ctx: &mut Ctx, code: u32) {
    ctx.set_last_error(code);
}

fn output_debug_string(ctx: &mut Ctx, s: u32, enc: Enc) -> Result<(), Fault> {
    if s != 0 {
        let text = enc.read(ctx.mem(), s)?;
        // The engine's debug output is its best progress signal: stdout.
        println!("[debug] {}", text.trim_end_matches(['\r', '\n']));
    }
    Ok(())
}

fn output_debug_string_a(ctx: &mut Ctx, s: u32) -> Result<(), Fault> {
    output_debug_string(ctx, s, Enc::A)
}

fn output_debug_string_w(ctx: &mut Ctx, s: u32) -> Result<(), Fault> {
    output_debug_string(ctx, s, Enc::W)
}

fn set_unhandled_exception_filter(ctx: &mut Ctx, filter: u32) -> u32 {
    ctx.process.unhandled_filter.swap(filter, Ordering::Relaxed)
}

/// Reports the exception and asks the caller to run its handler, which in
/// the CRT terminates the process. The filter registered with
/// `SetUnhandledExceptionFilter` is guest code and is not called here.
fn unhandled_exception_filter(ctx: &mut Ctx, pointers: u32) -> u32 {
    let record = ctx.mem().read_u32(pointers).unwrap_or(0);
    let code = ctx.mem().read_u32(record).unwrap_or(0);
    let address = ctx.mem().read_u32(record + 12).unwrap_or(0);
    eprintln!("xiii-recomp: unhandled guest exception {code:#010x} at {address:#010x}");
    1
}

fn set_console_ctrl_handler(_ctx: &mut Ctx, _handler: u32, _add: u32) -> bool {
    true
}

fn beep(_ctx: &mut Ctx, _frequency: u32, _duration: u32) -> bool {
    true
}

fn get_computer_name_a(ctx: &mut Ctx, buf: u32, size: u32) -> Result<bool, Fault> {
    let name = env_lookup(ctx, "COMPUTERNAME").unwrap_or_else(|| "XIII".into());
    let capacity = ctx.mem().read_u32(size)?;
    let len = Enc::A.len(&name);
    if capacity <= len {
        ctx.mem().write_u32(size, len + 1)?;
        return Ok(ctx.fail(ERROR_BUFFER_OVERFLOW, false));
    }
    Enc::A.write(ctx.mem(), buf, &name)?;
    ctx.mem().write_u32(size, len)?;
    Ok(true)
}

fn get_windows_directory_a(ctx: &mut Ctx, buf: u32, size: u32) -> Result<u32, Fault> {
    copy_out(ctx.mem(), Enc::A, buf, size, "C:\\WINDOWS")
}

fn get_system_directory_a(ctx: &mut Ctx, buf: u32, size: u32) -> Result<u32, Fault> {
    copy_out(ctx.mem(), Enc::A, buf, size, "C:\\WINDOWS\\system32")
}

fn get_process_working_set_size(ctx: &mut Ctx, process: u32, min: u32, max: u32) -> Result<bool, Fault> {
    if process != CURRENT_PROCESS {
        return Ok(ctx.fail(ERROR_INVALID_HANDLE, false));
    }
    put_u32(ctx.mem(), min, 200 * 1024)?;
    put_u32(ctx.mem(), max, 1380 * 1024)?;
    Ok(true)
}

fn system_message(code: u32) -> String {
    let text = match code {
        0 => "The operation completed successfully.",
        2 => "The system cannot find the file specified.",
        3 => "The system cannot find the path specified.",
        5 => "Access is denied.",
        6 => "The handle is invalid.",
        8 => "Not enough storage is available to process this command.",
        87 => "The parameter is incorrect.",
        122 => "The data area passed to a system call is too small.",
        126 => "The specified module could not be found.",
        127 => "The specified procedure could not be found.",
        183 => "Cannot create a file when that file already exists.",
        _ => return format!("Unknown error {code:#x}.\r\n"),
    };
    format!("{text}\r\n")
}

/// System messages and literal strings, without insert expansion.
#[allow(clippy::too_many_arguments)]
fn format_message_a(
    ctx: &mut Ctx,
    flags: u32,
    source: u32,
    id: u32,
    _language: u32,
    buf: u32,
    size: u32,
    _args: u32,
) -> Result<u32, Fault> {
    let message = if flags & FORMAT_MESSAGE_FROM_SYSTEM != 0 {
        system_message(id)
    } else if flags & FORMAT_MESSAGE_FROM_STRING != 0 && flags & FORMAT_MESSAGE_IGNORE_INSERTS != 0 {
        Enc::A.read(ctx.mem(), source)?
    } else {
        return Ok(ctx.fail(super::ERROR_CALL_NOT_IMPLEMENTED, 0));
    };
    let len = Enc::A.len(&message);
    if flags & FORMAT_MESSAGE_ALLOCATE_BUFFER != 0 {
        let mut heaps = ctx.process.heaps.lock().unwrap();
        let heap = heaps.get_mut(ctx.process.process_heap).expect("process heap");
        let Some(block) = heap.alloc(ctx.mem(), (len + 1).max(size), 0) else {
            drop(heaps);
            return Ok(ctx.fail(super::ERROR_NOT_ENOUGH_MEMORY, 0));
        };
        drop(heaps);
        Enc::A.write(ctx.mem(), block, &message)?;
        ctx.mem().write_u32(buf, block)?;
        return Ok(len);
    }
    if len + 1 > size {
        return Ok(ctx.fail(super::ERROR_INSUFFICIENT_BUFFER, 0));
    }
    Enc::A.write(ctx.mem(), buf, &message)?;
    Ok(len)
}

#[cfg(test)]
mod tests {
    use crate::win32::testing::TestEnv;

    #[test]
    fn command_line_and_environment() {
        let mut env = TestEnv::with_config(|c| c.args = vec!["-log".into(), "a b".into()]);
        let line = env.call("kernel32", "GetCommandLineA", &[]);
        assert_eq!(env.read_cstr(line), "\"C:\\XIII\\System\\XIII.exe\" -log \"a b\"");
        let wline = env.call("kernel32", "GetCommandLineW", &[]);
        assert_eq!(env.read_wstr(wline), env.read_cstr(line));

        let name = env.cstr("windir");
        let buf = env.alloc(64);
        assert_eq!(env.call("kernel32", "GetEnvironmentVariableA", &[name, buf, 64]), 10);
        assert_eq!(env.read_cstr(buf), "C:\\WINDOWS");
        assert_eq!(env.call("kernel32", "GetEnvironmentVariableA", &[name, buf, 5]), 11);
        let missing = env.cstr("NOPE");
        assert_eq!(env.call("kernel32", "GetEnvironmentVariableA", &[missing, buf, 64]), 0);
        assert_eq!(env.last_error(), super::ERROR_ENVVAR_NOT_FOUND);
        let value = env.cstr("yes");
        assert_eq!(env.call("kernel32", "SetEnvironmentVariableA", &[missing, value]), 1);
        assert_eq!(env.call("kernel32", "GetEnvironmentVariableA", &[missing, buf, 64]), 3);
        let src = env.cstr("%nope%\\%UNSET%\\x");
        assert_eq!(env.call("kernel32", "ExpandEnvironmentStringsA", &[src, buf, 64]), 14);
        assert_eq!(env.read_cstr(buf), "yes\\%UNSET%\\x");
        assert_eq!(env.call("kernel32", "SetEnvironmentVariableA", &[missing, 0]), 1);
        assert_eq!(env.call("kernel32", "GetEnvironmentVariableA", &[missing, buf, 64]), 0);

        let block = env.call("kernel32", "GetEnvironmentStrings", &[]);
        let first = env.read_cstr(block);
        assert!(first.contains('='), "{first}");
        let wblock = env.call("kernel32", "GetEnvironmentStringsW", &[]);
        assert_eq!(env.read_wstr(wblock), first);
        assert_eq!(env.call("kernel32", "FreeEnvironmentStringsA", &[block]), 1);
        assert_eq!(env.call("kernel32", "FreeEnvironmentStringsW", &[wblock]), 1);
    }

    #[test]
    fn version_and_system_info() {
        let mut env = TestEnv::new();
        assert_eq!(env.call("kernel32", "GetVersion", &[]), 0x0A28_0105);
        let info = env.alloc(284);
        env.mem().write_u32(info, 156).unwrap();
        assert_eq!(env.call("kernel32", "GetVersionExA", &[info]), 1);
        let fields: Vec<u32> = (1..5).map(|i| env.u32_at(info + i * 4)).collect();
        assert_eq!(fields, [5, 1, 2600, 2]);
        assert_eq!(env.read_cstr(info + 20), "Service Pack 2");
        assert_eq!(env.mem().read_u16(info + 148).unwrap(), 2);
        env.mem().write_u32(info, 100).unwrap();
        assert_eq!(env.call("kernel32", "GetVersionExA", &[info]), 0);
        env.mem().write_u32(info, 276).unwrap();
        assert_eq!(env.call("kernel32", "GetVersionExW", &[info]), 1);
        assert_eq!(env.read_wstr(info + 20), "Service Pack 2");

        let si = env.alloc(36);
        env.call("kernel32", "GetSystemInfo", &[si]);
        assert_eq!(env.u32_at(si + 4), 0x1000);
        assert_eq!(env.u32_at(si + 20), 1);
        assert_eq!(env.u32_at(si + 28), 0x1_0000);
        assert_eq!(env.call("kernel32", "IsProcessorFeaturePresent", &[3]), 1);
        assert_eq!(env.call("kernel32", "IsProcessorFeaturePresent", &[10]), 0);

        let startup = env.alloc(68);
        env.mem().fill(startup, 68, 0xff).unwrap();
        env.call("kernel32", "GetStartupInfoA", &[startup]);
        assert_eq!(env.u32_at(startup), 68);
        assert_eq!(env.u32_at(startup + 44), 0);
    }

    #[test]
    fn errors_and_misc() {
        let mut env = TestEnv::new();
        env.call("kernel32", "SetLastError", &[1234]);
        assert_eq!(env.call("kernel32", "GetLastError", &[]), 1234);
        assert_eq!(env.call("kernel32", "SetErrorMode", &[1]), 0);
        assert_eq!(env.call("kernel32", "SetErrorMode", &[0]), 1);
        assert_eq!(env.call("kernel32", "SetUnhandledExceptionFilter", &[0x401000]), 0);
        assert_eq!(env.call("kernel32", "SetUnhandledExceptionFilter", &[0]), 0x401000);
        assert_eq!(env.call("kernel32", "GetCurrentProcess", &[]), 0xFFFF_FFFF);
        let code = env.alloc(4);
        assert_eq!(env.call("kernel32", "GetExitCodeProcess", &[0xFFFF_FFFF, code]), 1);
        assert_eq!(env.u32_at(code), 259);
        let s = env.cstr("hello from the guest\n");
        env.call("kernel32", "OutputDebugStringA", &[s]);
        let buf = env.alloc(64);
        let size = env.alloc(4);
        env.mem().write_u32(size, 64).unwrap();
        assert_eq!(env.call("kernel32", "GetComputerNameA", &[buf, size]), 1);
        assert_eq!(env.read_cstr(buf), "XIII");
        assert_eq!(env.u32_at(size), 4);
        env.mem().write_u32(size, 2).unwrap();
        assert_eq!(env.call("kernel32", "GetComputerNameA", &[buf, size]), 0);
        assert_eq!(env.u32_at(size), 5);
        assert_eq!(env.call("kernel32", "GetWindowsDirectoryA", &[buf, 64]), 10);
        assert_eq!(env.call("kernel32", "GetSystemDirectoryA", &[buf, 4]), 20);
        let ptr = env.alloc(4);
        let n = env.call("kernel32", "FormatMessageA", &[0x1100, 0, 2, 0, ptr, 0, 0]);
        let message = env.u32_at(ptr);
        assert_eq!(env.read_cstr(message), "The system cannot find the file specified.\r\n");
        assert_eq!(n as usize, env.read_cstr(message).len());
        assert_eq!(env.call("kernel32", "CreateProcessA", &[0; 10]), 0);
    }
}
