//! `--trace`: host import calls with arguments and results, and optionally
//! every guest function entry. Lines go to stderr so that stdout keeps the
//! game's own log.

use std::fmt::Write as _;
use std::io::Write as _;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::cpu::{Cpu, EAX, ESP, GuestFn};
use crate::mem::GuestMemory;
use crate::win32::Process;

use super::{backtrace, thread_state};

/// What to trace. Lifted code only reaches the tracing paths when the
/// pipeline routes the traced calls through dispatch.
#[derive(Clone, Copy, Debug, Default)]
pub struct Trace {
    /// Calls to host imports.
    pub imports: bool,
    /// Entries of guest functions.
    pub calls: bool,
}

/// Whether trace lines are written; `hold_for` delays the start.
static LIVE: AtomicBool = AtomicBool::new(true);

/// Holds back all trace output for `delay`, so that a trace can begin
/// at the point of interest instead of slowing down everything before it.
pub fn hold_for(delay: Duration) -> std::io::Result<()> {
    LIVE.store(false, Ordering::Relaxed);
    std::thread::Builder::new().name("trace-after".into()).spawn(move || {
        std::thread::sleep(delay);
        LIVE.store(true, Ordering::Relaxed);
        line(0, format_args!("tracing starts"));
    })?;
    Ok(())
}

fn live() -> bool {
    LIVE.load(Ordering::Relaxed)
}

/// Lower-case name fragments: when set, only host imports whose
/// `DLL!Symbol` contains one of them are traced.
static FILTER: OnceLock<Vec<String>> = OnceLock::new();

/// Restricts import tracing to imports whose `DLL!Symbol` contains one of
/// `fragments` (case-insensitive). Only the first call has an effect.
pub fn set_filter(fragments: &[String]) {
    let _ = FILTER.set(fragments.iter().map(|f| f.to_ascii_lowercase()).collect());
}

fn selected(name: &str) -> bool {
    FILTER.get().is_none_or(|fragments| {
        let name = name.to_ascii_lowercase();
        fragments.iter().any(|f| name.contains(f.as_str()))
    })
}

/// Writes one trace line for guest thread `tid`.
pub fn line(tid: u32, args: std::fmt::Arguments) {
    if !live() {
        return;
    }
    let mut err = std::io::stderr().lock();
    let _ = writeln!(err, "[trace {tid:04x}] {args}");
}

fn tid(cpu: &Cpu) -> u32 {
    // SAFETY: tracing only runs on runtime CPUs.
    unsafe { thread_state(cpu) }.map_or(0, |t| t.id)
}

fn process<'a>(cpu: &Cpu) -> &'a Process {
    // SAFETY: tracing only runs on CPUs attached to a process.
    unsafe { &*cpu.process.cast::<Process>() }
}

impl Trace {
    pub fn guest_call(&self, cpu: &Cpu, target: u32) {
        if !live() {
            return;
        }
        let process = process(cpu);
        let ret = process.mem.read_u32(cpu.regs[ESP]).unwrap_or(0);
        line(
            tid(cpu),
            format_args!(
                "call {} from {}",
                backtrace::describe(process, target),
                backtrace::describe(process, ret)
            ),
        );
    }

    /// Runs the host import `f` bound to stub `target`, tracing it.
    pub fn host_call(&self, cpu: &mut Cpu, target: u32, f: GuestFn) {
        if !live() {
            // SAFETY: host imports follow the guest ABI.
            unsafe { f(cpu) };
            return;
        }
        let process = process(cpu);
        let (name, slots, wide) = {
            let loader = process.loader.read().unwrap();
            match loader.stub_at(target) {
                Some(stub) => {
                    let bytes = crate::win32::host_table().get(&stub.dll, &stub.symbol).and_then(|h| h.stack_bytes);
                    let slots = bytes.map_or(4, |b| (b / 4) as usize);
                    let wide = stub.symbol.ends_with('W');
                    (format!("{}!{}", stub.dll.to_ascii_uppercase(), stub.symbol), slots, wide)
                }
                None => (format!("{target:#010x}"), 4, false),
            }
        };
        let esp = cpu.regs[ESP];
        let ret = process.mem.read_u32(esp).unwrap_or(0);
        let caller = backtrace::describe(process, ret);
        if !selected(&name) && !selected(&caller) {
            // SAFETY: host imports follow the guest ABI.
            unsafe { f(cpu) };
            return;
        }
        let mut text = String::new();
        for i in 0..slots.min(12) as u32 {
            let arg = process.mem.read_u32(esp.wrapping_add(4 + 4 * i)).unwrap_or(0);
            if i > 0 {
                text.push_str(", ");
            }
            let _ = write!(text, "{arg:#x}");
            if let Some(s) = guest_string(&process.mem, arg, wide) {
                let _ = write!(text, " {s:?}");
            }
        }
        let id = tid(cpu);
        line(id, format_args!("{name}({text}) from {caller}"));
        // SAFETY: host imports follow the guest ABI.
        unsafe { f(cpu) };
        if super::is_unwinding(cpu) {
            line(id, format_args!("{name} -> unwinding"));
        } else {
            line(id, format_args!("{name} -> {:#x}", cpu.regs[EAX]));
        }
    }
}

/// A short printable string at `addr`, if there plausibly is one.
fn guest_string(mem: &GuestMemory, addr: u32, wide: bool) -> Option<String> {
    if addr < 0x1_0000 {
        return None;
    }
    let text = if wide {
        let units = mem.read_wstr(addr).ok()?;
        String::from_utf16_lossy(&units[..units.len().min(96)])
    } else {
        let bytes = mem.read_cstr_max(addr, 96).ok()?;
        String::from_utf8(bytes).ok()?
    };
    let printable = text.chars().all(|c| !c.is_control() || c == '\n' || c == '\r' || c == '\t');
    (text.len() >= 2 && printable).then_some(text)
}
