//! Fatal stops: unimplemented imports and unrecoverable guest errors.
//!
//! An import the runtime does not implement still gets its own `GuestFn`,
//! so that calling it names the symbol. `GuestFn` carries no context, so
//! each missing symbol is bound to one instance of a const-generic trap
//! function from a fixed pool; the instance index selects the name.

use std::collections::HashMap;
use std::fmt::Display;
use std::io::Write;
use std::sync::{Mutex, OnceLock};

use crate::cpu::{Cpu, ESP, GuestFn};

/// Exit status of the process after a fatal stop.
pub const FATAL_EXIT_CODE: i32 = 70;

/// Number of distinct missing symbols that get their own trap.
pub const TRAP_POOL: usize = 4096;

/// Reports a fatal condition on stderr and ends the process.
pub fn fatal(message: impl Display) -> ! {
    let mut err = std::io::stderr().lock();
    let _ = writeln!(err, "xiii-recomp: fatal: {message}");
    let _ = err.flush();
    drop(err);
    crate::fatal::report(&message.to_string());
    std::process::exit(FATAL_EXIT_CODE)
}

#[derive(Default)]
struct Traps {
    names: Vec<(String, String)>,
    by_name: HashMap<(String, String), usize>,
}

fn traps() -> &'static Mutex<Traps> {
    static TRAPS: OnceLock<Mutex<Traps>> = OnceLock::new();
    TRAPS.get_or_init(Default::default)
}

/// The trap bound to `dll!symbol`, shared by every process.
pub fn missing_import(dll: &str, symbol: &str) -> GuestFn {
    let mut t = traps().lock().unwrap();
    let key = (dll.to_string(), symbol.to_string());
    let index = match t.by_name.get(&key) {
        Some(&index) => index,
        None => {
            let index = t.names.len();
            t.names.push(key.clone());
            t.by_name.insert(key, index);
            index
        }
    };
    if index < TRAP_POOL { TRAP_FNS[index / 256][(index / 16) % 16][index % 16] } else { overflow_trap }
}

/// The message printed when trap `index` is called with `cpu`.
pub fn trap_message(cpu: &Cpu, index: usize) -> String {
    let name = traps()
        .lock()
        .unwrap()
        .names
        .get(index)
        .map(|(dll, symbol)| format!("{dll}!{symbol}"))
        .unwrap_or_else(|| "<unknown import>".to_string());
    let esp = cpu.regs[ESP];
    let process = (!cpu.process.is_null()).then(|| unsafe { &*cpu.process.cast::<super::Process>() });
    let ret = process.and_then(|p| p.mem.read_u32(esp).ok());
    match (ret, process) {
        (Some(ret), Some(process)) => {
            let engine = crate::runtime::backtrace::engine_error(process)
                .map(|e| format!("\nengine error history: {e}"))
                .unwrap_or_default();
            format!(
                "unimplemented import {name} called from {} (esp {esp:#010x})\n{}{engine}",
                crate::runtime::backtrace::describe(process, ret),
                crate::runtime::backtrace::guest_backtrace(process, esp, 16)
            )
        }
        _ => format!("unimplemented import {name} called with unreadable esp {esp:#010x}"),
    }
}

unsafe extern "C" fn trap<const N: usize>(cpu: *mut Cpu) {
    fatal(trap_message(unsafe { &*cpu }, N))
}

unsafe extern "C" fn overflow_trap(cpu: *mut Cpu) {
    fatal(trap_message(unsafe { &*cpu }, usize::MAX))
}

macro_rules! trap_row {
    ($b:expr) => {
        [
            trap::<{ $b + 0 }>, trap::<{ $b + 1 }>, trap::<{ $b + 2 }>, trap::<{ $b + 3 }>,
            trap::<{ $b + 4 }>, trap::<{ $b + 5 }>, trap::<{ $b + 6 }>, trap::<{ $b + 7 }>,
            trap::<{ $b + 8 }>, trap::<{ $b + 9 }>, trap::<{ $b + 10 }>, trap::<{ $b + 11 }>,
            trap::<{ $b + 12 }>, trap::<{ $b + 13 }>, trap::<{ $b + 14 }>, trap::<{ $b + 15 }>,
        ]
    };
}

macro_rules! trap_block {
    ($b:expr) => {
        [
            trap_row!($b + 0), trap_row!($b + 16), trap_row!($b + 32), trap_row!($b + 48),
            trap_row!($b + 64), trap_row!($b + 80), trap_row!($b + 96), trap_row!($b + 112),
            trap_row!($b + 128), trap_row!($b + 144), trap_row!($b + 160), trap_row!($b + 176),
            trap_row!($b + 192), trap_row!($b + 208), trap_row!($b + 224), trap_row!($b + 240),
        ]
    };
}

static TRAP_FNS: [[[GuestFn; 16]; 16]; 16] = [
    trap_block!(0), trap_block!(256), trap_block!(512), trap_block!(768),
    trap_block!(1024), trap_block!(1280), trap_block!(1536), trap_block!(1792),
    trap_block!(2048), trap_block!(2304), trap_block!(2560), trap_block!(2816),
    trap_block!(3072), trap_block!(3328), trap_block!(3584), trap_block!(3840),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_missing_symbol_gets_its_own_trap() {
        let a = missing_import("TESTDLL", "First");
        let b = missing_import("TESTDLL", "Second");
        let again = missing_import("TESTDLL", "First");
        assert_ne!(a as usize, b as usize);
        assert_eq!(a as usize, again as usize);
    }

    #[test]
    fn trap_message_names_symbol_and_return_address() {
        // Child mode: actually run the trap; the parent checks the outcome.
        if std::env::var_os("XIII_TRAP_CHILD").is_some() {
            let env = crate::win32::testing::TestEnv::new();
            let mut env = env;
            let f = missing_import("FAKE32", "DoSomething");
            env.push_call(&[1, 2], 0x1234_5678);
            unsafe { f(&mut *env.cpu) };
            unreachable!("a trap never returns");
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "win32::trap::tests::trap_message_names_symbol_and_return_address"])
            .env("XIII_TRAP_CHILD", "1")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(FATAL_EXIT_CODE), "stderr: {stderr}");
        assert!(
            stderr.contains("unimplemented import FAKE32!DoSomething called from 0x12345678"),
            "stderr: {stderr}"
        );
    }
}
