//! Guest addresses in human terms, and a heuristic guest backtrace.

use std::fmt::Write as _;

use crate::win32::Process;

/// `Module.dll+0xRVA (0xADDRESS)`, `KERNEL32!Symbol` for import stubs, or
/// the bare address.
pub fn describe(process: &Process, addr: u32) -> String {
    let loader = process.loader.read().unwrap();
    if let Some(stub) = loader.stub_at(addr) {
        return format!("{}!{}", stub.dll.to_ascii_uppercase(), stub.symbol);
    }
    match loader.module_containing(addr) {
        Some(m) => format!("{}+{:#x} ({addr:#010x})", m.name, addr - m.base),
        None => format!("{addr:#010x}"),
    }
}

/// The engine's error history (`GErrorHist` exported by Core.dll): the
/// message and guarded call history of the last `appErrorf`, if any.
pub fn engine_error(process: &Process) -> Option<String> {
    let loader = process.loader.try_read().ok()?;
    let core = loader.module_by_name("Core.dll")?;
    let export = core.image.as_ref()?.exports.iter().find(|e| e.name.as_deref() == Some("?GErrorHist@@3PADA"))?;
    let text = process.mem.read_cstr_max(core.base + export.rva, 4096).ok()?;
    let text = String::from_utf8_lossy(&text).trim().to_string();
    // The launcher primes it with this text before running the engine, so
    // that a crash only has to append the guarded call history.
    let primed = text.strip_prefix("General protection fault!").is_some_and(|rest| rest.trim() == "History:");
    (!text.is_empty() && !primed).then_some(text)
}

/// Whether the bytes before `ret` end with a `call` instruction.
fn follows_call(process: &Process, ret: u32) -> bool {
    let Ok(bytes) = process.mem.read_bytes(ret.wrapping_sub(7), 7) else { return false };
    // call rel32
    if bytes[2] == 0xE8 {
        return true;
    }
    // call r/m32 with ModRM forms of 2, 3, 4, 6 and 7 bytes.
    let modrm_call = |b: u8| (b >> 3) & 7 == 2;
    (bytes[5] == 0xFF && modrm_call(bytes[6]) && bytes[6] >> 6 == 3)
        || (bytes[5] == 0xFF && modrm_call(bytes[6]) && bytes[6] >> 6 == 0 && bytes[6] & 7 != 4 && bytes[6] & 7 != 5)
        || (bytes[4] == 0xFF && modrm_call(bytes[5]) && bytes[5] >> 6 == 1)
        || (bytes[4] == 0xFF && modrm_call(bytes[5]) && bytes[5] >> 6 == 0 && bytes[5] & 7 == 4)
        || (bytes[3] == 0xFF && modrm_call(bytes[4]) && bytes[4] >> 6 == 1 && bytes[4] & 7 == 4)
        || (bytes[1] == 0xFF && modrm_call(bytes[2]) && (bytes[2] >> 6 == 2 || bytes[2] & 0xC7 == 5))
        || (bytes[0] == 0xFF && modrm_call(bytes[1]) && bytes[1] >> 6 == 2 && bytes[1] & 7 == 4)
}

/// Scans the guest stack upwards from `esp` for values that look like
/// return addresses into game code and lists up to `max` of them, innermost
/// first. Stale values from dead frames can show up; it is a heuristic.
pub fn guest_backtrace(process: &Process, esp: u32, max: usize) -> String {
    let mut out = String::from("guest stack (heuristic):");
    let mut found = 0;
    let loader = process.loader.read().unwrap();
    for i in 0..0x8000u32 {
        let at = esp.wrapping_add(4 * i);
        let Ok(value) = process.mem.read_u32(at) else { break };
        let Some(m) = loader.module_containing(value) else { continue };
        if m.host || !follows_call(process, value) {
            continue;
        }
        let _ = write!(out, "\n  [{at:#010x}] {}+{:#x} ({value:#010x})", m.name, value - m.base);
        found += 1;
        if found == max {
            break;
        }
    }
    if found == 0 {
        out.push_str(" nothing recognizable");
    }
    out
}
