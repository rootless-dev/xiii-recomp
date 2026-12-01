//! KERNEL32.
//!
//! Structured exception handling (`RaiseException`, `RtlUnwind`) is not
//! implemented here on purpose. Dispatching an exception means walking the
//! SEH chain at `fs:[0]` and calling each guest handler with an
//! `EXCEPTION_RECORD` and `CONTEXT`; C++ `catch` handlers then resume
//! execution at a continuation address in the middle of a guest function
//! with a rewritten ESP/EBP, and `RtlUnwind` calls every intermediate
//! handler before cutting the chain. Both need the recompiled-code runner
//! to call guest functions from the host and to resume at an arbitrary
//! guest address, so they stay traps until that interface exists.
//! `ExitThread` is missing for the same reason: it must unwind the host
//! frames of the running guest thread.

use super::abi::Ctx;
use super::table::HostTable;
use super::text;
use crate::mem::{Fault, GuestMemory};

mod file;
mod locale;
mod memory;
mod module;
mod process;
mod sync;
mod threads;
mod time;

pub use time::{now_file_time, tick_count};

pub const ERROR_SUCCESS: u32 = 0;
pub const ERROR_INVALID_FUNCTION: u32 = 1;
pub const ERROR_FILE_NOT_FOUND: u32 = 2;
pub const ERROR_PATH_NOT_FOUND: u32 = 3;
pub const ERROR_ACCESS_DENIED: u32 = 5;
pub const ERROR_INVALID_HANDLE: u32 = 6;
pub const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;
pub const ERROR_NO_MORE_FILES: u32 = 18;
pub const ERROR_NOT_SUPPORTED: u32 = 50;
pub const ERROR_FILE_EXISTS: u32 = 80;
pub const ERROR_INVALID_PARAMETER: u32 = 87;
pub const ERROR_CALL_NOT_IMPLEMENTED: u32 = 120;
pub const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
pub const ERROR_MOD_NOT_FOUND: u32 = 126;
pub const ERROR_PROC_NOT_FOUND: u32 = 127;
pub const ERROR_NEGATIVE_SEEK: u32 = 131;
pub const ERROR_DIR_NOT_EMPTY: u32 = 145;
pub const ERROR_ALREADY_EXISTS: u32 = 183;
pub const ERROR_ENVVAR_NOT_FOUND: u32 = 203;
pub const ERROR_MORE_DATA: u32 = 234;
pub const ERROR_NO_MORE_ITEMS: u32 = 259;
pub const ERROR_NOT_OWNER: u32 = 288;
pub const ERROR_NOACCESS: u32 = 998;
pub const ERROR_INVALID_FLAGS: u32 = 1004;
pub const ERROR_RESOURCE_DATA_NOT_FOUND: u32 = 1812;
pub const ERROR_RESOURCE_TYPE_NOT_FOUND: u32 = 1813;
pub const ERROR_RESOURCE_NAME_NOT_FOUND: u32 = 1814;
pub const ERROR_PRIVILEGE_NOT_HELD: u32 = 1314;
pub const ERROR_TOO_MANY_POSTS: u32 = 298;

pub fn register(t: &mut HostTable) {
    memory::register(t);
    module::register(t);
    process::register(t);
    locale::register(t);
    file::register(t);
    sync::register(t);
    threads::register(t);
    time::register(t);
}

/// String encoding of an `A` or `W` entry point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Enc {
    A,
    W,
}

impl Enc {
    /// Bytes per character unit.
    pub fn unit(self) -> u32 {
        match self {
            Enc::A => 1,
            Enc::W => 2,
        }
    }

    pub fn read(self, mem: &GuestMemory, ptr: u32) -> Result<String, Fault> {
        Ok(match self {
            Enc::A => text::ansi_to_string(&mem.read_cstr(ptr)?),
            Enc::W => text::wide_to_string(&mem.read_wstr(ptr)?),
        })
    }

    /// Reads an optional string (null pointer gives `None`).
    pub fn read_opt(self, mem: &GuestMemory, ptr: u32) -> Result<Option<String>, Fault> {
        if ptr == 0 { Ok(None) } else { self.read(mem, ptr).map(Some) }
    }

    /// The encoded string without terminator.
    pub fn encode(self, s: &str) -> Vec<u8> {
        match self {
            Enc::A => text::string_to_ansi(s),
            Enc::W => s.encode_utf16().flat_map(u16::to_le_bytes).collect(),
        }
    }

    /// Length in character units.
    pub fn len(self, s: &str) -> u32 {
        self.encode(s).len() as u32 / self.unit()
    }

    /// Writes the string and its terminator.
    pub fn write(self, mem: &GuestMemory, ptr: u32, s: &str) -> Result<(), Fault> {
        let mut bytes = self.encode(s);
        bytes.extend(std::iter::repeat_n(0, self.unit() as usize));
        mem.write_bytes(ptr, &bytes)
    }
}

/// The common Win32 buffer convention: when `s` and its terminator fit in
/// `size` characters, copies them and returns the length without the
/// terminator; otherwise returns the size needed including the terminator
/// and writes nothing.
pub fn copy_out(mem: &GuestMemory, enc: Enc, buf: u32, size: u32, s: &str) -> Result<u32, Fault> {
    let len = enc.len(s);
    if len < size && buf != 0 {
        enc.write(mem, buf, s)?;
        Ok(len)
    } else {
        Ok(len + 1)
    }
}

/// Writes a sequence of little-endian `u32` fields at `ptr`.
pub fn write_u32s(mem: &GuestMemory, ptr: u32, values: &[u32]) -> Result<(), Fault> {
    let bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
    mem.write_bytes(ptr, &bytes)
}

/// Optional output pointer: writes when non-null.
pub fn put_u32(mem: &GuestMemory, ptr: u32, value: u32) -> Result<(), Fault> {
    if ptr != 0 { mem.write_u32(ptr, value) } else { Ok(()) }
}

/// `SetLastError` + return value, for one-line failure exits.
pub fn fail<T>(ctx: &mut Ctx, code: u32, value: T) -> T {
    ctx.fail(code, value)
}

#[cfg(test)]
mod tests {
    use crate::win32::testing::TestEnv;

    /// Wide-character entry points and the simple calls that share their
    /// implementation with an already tested sibling.
    #[test]
    fn wide_variants_and_simple_calls() {
        let mut env = TestEnv::new();
        std::fs::write(env.dir.path().join("System/a.txt"), b"x").unwrap();
        let buf = env.alloc(520);
        assert_eq!(env.call("kernel32", "GetCurrentDirectoryW", &[260, buf]), 14);
        assert_eq!(env.read_wstr(buf), "C:\\XIII\\System");
        let file = env.wstr("A.TXT");
        assert_eq!(env.call("kernel32", "GetFileAttributesW", &[file]), 0x20);
        assert_eq!(env.call("kernel32", "SetFileAttributesW", &[file, 0x80]), 1);
        assert_eq!(env.call("kernel32", "GetFullPathNameW", &[file, 260, buf, 0]), 20);
        assert_eq!(env.read_wstr(buf), "C:\\XIII\\System\\A.TXT");
        let moved = env.wstr("b.txt");
        assert_eq!(env.call("kernel32", "MoveFileW", &[file, moved]), 1);
        assert_eq!(env.call("kernel32", "DeleteFileW", &[moved]), 1);
        let dir = env.wstr("Sub");
        assert_eq!(env.call("kernel32", "CreateDirectoryW", &[dir, 0]), 1);
        assert_eq!(env.call("kernel32", "SetCurrentDirectoryW", &[dir]), 1);
        let up = env.wstr("..");
        assert_eq!(env.call("kernel32", "SetCurrentDirectoryW", &[up]), 1);
        assert_eq!(env.call("kernel32", "RemoveDirectoryW", &[dir]), 1);
        let root = env.wstr("C:\\");
        assert_eq!(env.call("kernel32", "GetDriveTypeW", &[root]), 3);

        let name = env.wstr("TEMP");
        assert_eq!(env.call("kernel32", "GetEnvironmentVariableW", &[name, buf, 260]), 12);
        assert_eq!(env.read_wstr(buf), "C:\\XIII\\Temp");
        let value = env.wstr("D:\\tmp");
        assert_eq!(env.call("kernel32", "SetEnvironmentVariableW", &[name, value]), 1);
        assert_eq!(env.call("kernel32", "GetEnvironmentVariableW", &[name, buf, 260]), 6);
        let block = env.call("kernel32", "GetEnvironmentStringsA", &[]);
        assert_ne!(block, 0);
        let startup = env.alloc(68);
        env.call("kernel32", "GetStartupInfoW", &[startup]);
        assert_eq!(env.u32_at(startup), 68);
        let text = env.wstr("wide debug line");
        env.call("kernel32", "OutputDebugStringW", &[text]);

        let event = env.wstr("WideEvent");
        let e = env.call("kernel32", "CreateEventW", &[0, 1, 1, event]);
        assert_eq!(env.call("kernel32", "WaitForSingleObjectEx", &[e, 0, 0]), 0);
        let m = env.call("kernel32", "CreateMutexW", &[0, 0, 0]);
        assert_eq!(env.call("kernel32", "WaitForSingleObject", &[m, 0]), 0);
        let s = env.call("kernel32", "CreateSemaphoreW", &[0, 0, 1, 0]);
        assert_eq!(env.call("kernel32", "WaitForSingleObject", &[s, 0]), 0x102);

        let out = env.call("kernel32", "GetStdHandle", &[-11i32 as u32]);
        let written = env.alloc(4);
        assert_eq!(env.call("kernel32", "WriteConsoleW", &[out, text, 4, written, 0]), 1);
        assert_eq!(env.u32_at(written), 4);
        assert_eq!(env.call("kernel32", "SetConsoleMode", &[out, 3]), 1);
        let input = env.call("kernel32", "GetStdHandle", &[-10i32 as u32]);
        assert_eq!(env.call("kernel32", "PeekConsoleInputA", &[input, buf, 1, written]), 1);
        assert_eq!(env.u32_at(written), 0);
        assert_eq!(env.call("kernel32", "SetConsoleCtrlHandler", &[0, 1]), 1);
        assert_eq!(env.call("kernel32", "GetConsoleCP", &[]), 437);
        assert_eq!(env.call("kernel32", "GetConsoleOutputCP", &[]), 437);
        assert_eq!(env.call("kernel32", "GetOEMCP", &[]), 437);

        for f in ["GetSystemDefaultLCID", "GetThreadLocale", "GetUserDefaultLangID", "GetSystemDefaultLangID"] {
            assert_eq!(env.call("kernel32", f, &[]), 0x409, "{f}");
        }
        assert_eq!(env.call("kernel32", "IsValidLocale", &[0x409, 2]), 1);
        assert_eq!(env.call("kernel32", "IsValidLocale", &[0x411, 2]), 0);
        assert_eq!(env.call("kernel32", "IsDBCSLeadByte", &[0x81]), 0);
        assert_eq!(env.call("kernel32", "GetCurrentProcessId", &[]), crate::win32::thread::PROCESS_ID);
        assert_eq!(env.call("kernel32", "SetHandleCount", &[40]), 40);
        assert_eq!(env.call("kernel32", "Beep", &[440, 1]), 1);
        assert_eq!(env.call("kernel32", "TerminateProcess", &[0x1234, 1]), 0);
        assert_eq!(env.call("kernel32", "CreateProcessW", &[0; 10]), 0);
        let range = env.alloc(8);
        assert_eq!(env.call("kernel32", "GetProcessWorkingSetSize", &[0xFFFF_FFFF, range, range + 4]), 1);
        assert!(env.u32_at(range) < env.u32_at(range + 4));
        let st = env.alloc(16);
        assert_eq!(env.call("kernel32", "SetSystemTime", &[st]), 0);

        let record = env.alloc(16);
        env.mem().write_u32(record, 0xC000_0005).unwrap();
        env.mem().write_u32(record + 12, 0x0040_1234).unwrap();
        let pointers = env.alloc(8);
        env.mem().write_u32(pointers, record).unwrap();
        assert_eq!(env.call("kernel32", "UnhandledExceptionFilter", &[pointers]), 1);
    }

    #[test]
    fn memory_aliases_and_module_ex_variants() {
        let mut env = TestEnv::new();
        let h = env.call("kernel32", "LocalAlloc", &[0, 16]);
        assert_eq!(env.call("kernel32", "LocalLock", &[h]), h);
        assert_eq!(env.call("kernel32", "LocalHandle", &[h]), h);
        assert_eq!(env.call("kernel32", "GlobalHandle", &[h]), h);
        assert_eq!(env.call("kernel32", "LocalUnlock", &[h]), 0);
        let g = env.call("kernel32", "GlobalReAlloc", &[h, 64, 0x40]);
        assert_eq!(env.call("kernel32", "GlobalSize", &[g]), 64);
        assert_eq!(env.call("kernel32", "IsBadHugeReadPtr", &[g, 64]), 0);
        assert_eq!(env.call("kernel32", "IsBadHugeWritePtr", &[0, 4]), 1);
        let heap = env.process.process_heap;
        assert!(env.call("kernel32", "HeapCompact", &[heap, 0]) > 0);
        assert_eq!(env.call("kernel32", "HeapWalk", &[heap, 0]), 0);

        let k32 = env.cstr("kernel32.dll");
        let base = env.call("kernel32", "LoadLibraryExA", &[k32, 0, 0]);
        assert_ne!(base, 0);
        let wk32 = env.wstr("KERNEL32");
        assert_eq!(env.call("kernel32", "LoadLibraryExW", &[wk32, 0, 0]), base);
        let rsrc = env.wstr("NAME");
        assert_eq!(env.call("kernel32", "FindResourceW", &[base, rsrc, 10]), 0, "pseudo-modules have no resources");
        assert_eq!(env.call("kernel32", "FreeResource", &[0]), 0);
    }
}
