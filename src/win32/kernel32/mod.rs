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
