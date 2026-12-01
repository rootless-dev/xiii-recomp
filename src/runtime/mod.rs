//! Runs the recompiled game: lifted code, dispatch, guest threads and
//! non-local control transfers.
//!
//! # Non-local transfers
//!
//! Every guest call is a host call, so a guest frame normally lives exactly
//! as long as the host frame of the lifted function running it. Windows
//! code breaks that pairing in three ways:
//!
//! * a C++ `catch` continuation, `longjmp` or `RtlUnwind` to a target IP
//!   jumps into an outer frame with a reset ESP (`Unwind::Jump`);
//! * an SEH `__except` block is *called* by `_except_handler3`, resets ESP
//!   to its own function's frame and finally returns from that function,
//!   into a host frame that belongs to the exception dispatcher
//!   (`Unwind::Return`);
//! * `ExitThread` abandons every frame of the thread (`Unwind::Exit`).
//!
//! All three are handled the same way: the runtime records the transfer in
//! the thread's [`ThreadState`] and every host frame returns, from the
//! innermost outwards, until one claims it. Lifted call sites notice
//! because `Cpu::ret_addr` no longer holds their return address and ask
//! [`resolve`] what to do: continue (the transfer lands right after this
//! call), resume one of their own blocks (a catch continuation in this
//! frame), re-enter the target as a fresh call (its frame's host frame is
//! gone), or return at once. Host code that calls guest code does the same
//! through [`call_guest`]. Since unwinding only ever happens by returning,
//! Rust frames on the way drop their values normally.

pub mod backtrace;
pub mod code;
pub mod dispatch;
pub mod dynamic;
pub mod fault;
pub mod pipeline;
pub mod runner;
pub mod seh;
pub mod trace;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use crate::cpu::{Cpu, EAX, ESP};
use crate::lift::helpers::{ACTION_CONTINUE, ACTION_PROPAGATE, ACTION_RESUME};
use crate::win32::Process;
use code::Code;
use trace::Trace;

/// `Cpu::ret_addr` while a non-local transfer is in progress: no call site
/// has it as its return address, so every one of them checks in.
pub const NO_RETURN: u32 = 0xFFFF_FFFF;
/// Return address host code pushes when it calls guest code.
pub const HOST_RETURN: u32 = 0xFFFF_FFF0;

/// The recompiled program and everything that runs it.
pub struct Runtime {
    pub process: Arc<Process>,
    pub code: Code,
    pub trace: Trace,
    /// Bases of the DLLs whose entry points ran, in initialization order.
    pub initialized: std::sync::Mutex<Vec<u32>>,
    /// `--fake-import` overrides, by import stub address.
    pub fakes: std::collections::HashMap<u32, FakeImport>,
    pub log: Option<LogHook>,
    /// Memory blocks whose code was lifted at run time.
    pub dynamic: dynamic::DynamicRegions,
}

/// Mirrors the engine's log on stdout as it is written: UE2 buffers its log
/// file, so a run that stops early would otherwise show nothing. Every
/// line goes through the virtual `Serialize(text, event)` of the device in
/// Core's `GLog`, which is called through dispatch.
pub struct LogHook {
    /// Guest address of the `GLog` pointer.
    pub slot: u32,
    /// Device `GLog` pointed to when `serialize` was read, and the first
    /// entry of its vtable.
    pub device: std::sync::atomic::AtomicU32,
    pub serialize: std::sync::atomic::AtomicU32,
}

impl LogHook {
    /// Finds `GLog` among Core.dll's exports.
    pub fn new(process: &Process) -> Option<LogHook> {
        let loader = process.loader.read().unwrap();
        let core = loader.module_by_name("Core.dll")?;
        let export =
            core.image.as_ref()?.exports.iter().find(|e| e.name.as_deref() == Some("?GLog@@3PAVFOutputDevice@@A"))?;
        Some(LogHook { slot: core.base + export.rva, device: Default::default(), serialize: Default::default() })
    }

    /// Whether a call to `target` is the log device's `Serialize`.
    #[inline]
    pub fn is_serialize(&self, cpu: &Cpu, mem: &crate::mem::GuestMemory, target: u32) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        // SAFETY: the slot lies in Core.dll's mapped data section.
        let device = unsafe { crate::lift::helpers::guest_u32(cpu, self.slot) };
        if device != self.device.load(Relaxed) {
            let vtable = mem.read_u32(device).unwrap_or(0);
            self.serialize.store(mem.read_u32(vtable).unwrap_or(0), Relaxed);
            self.device.store(device, Relaxed);
        }
        device != 0 && target == self.serialize.load(Relaxed)
    }
}

/// A debugging override for an import the runtime does not implement: it
/// returns a fixed value and pops a fixed number of argument bytes. It is
/// not an implementation; it lets a run continue past a known gap.
#[derive(Clone, Debug)]
pub struct FakeImport {
    pub name: String,
    pub value: u32,
    pub arg_bytes: u32,
    pub calls: std::sync::Arc<std::sync::atomic::AtomicU32>,
}

/// A guest fault caught by the signal handler, waiting to be raised as a
/// guest exception by the caller of the function that faulted.
#[derive(Clone, Copy, Debug)]
pub struct PendingFault {
    pub code: u32,
    /// Guest instruction that faulted (best effort, from source locations).
    pub eip: u32,
    /// Guest address accessed, for access violations.
    pub address: u32,
    pub write: bool,
}

/// A non-local transfer in progress.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unwind {
    /// The guest returned to `ra`, popped from `slot`, which is not the
    /// call site whose host frame received the return; `regs` and `eflags`
    /// are the state it returned with.
    Return { ra: u32, slot: u32, regs: [u32; 8], eflags: u32 },
    /// The guest continues at `target` with the saved registers, in the
    /// frame that contains `regs[ESP]`.
    Jump { target: u32, regs: [u32; 8], eflags: u32 },
    /// The thread is ending with this exit code.
    Exit { code: u32 },
}

/// Runtime state of one guest thread, reachable from its `Cpu::thread`.
pub struct ThreadState {
    pub runtime: Arc<Runtime>,
    pub id: u32,
    pub unwind: Option<Unwind>,
    pub fault: Option<PendingFault>,
}

impl ThreadState {
    pub fn new(runtime: Arc<Runtime>, id: u32) -> Box<ThreadState> {
        Box::new(ThreadState { runtime, id, unwind: None, fault: None })
    }
}

/// The thread state of a CPU run by the runtime.
///
/// # Safety
/// `cpu.thread` must be null or point to the live `ThreadState` of the
/// thread running `cpu`, not otherwise borrowed.
pub unsafe fn thread_state<'a>(cpu: &Cpu) -> Option<&'a mut ThreadState> {
    unsafe { cpu.thread.cast::<ThreadState>().as_mut() }
}

/// Whether a non-local transfer is passing through the current host frame.
pub fn is_unwinding(cpu: &Cpu) -> bool {
    // SAFETY: `Cpu::thread` is only ever set by the runner to the state of
    // the thread that owns the CPU.
    unsafe { thread_state(cpu) }.is_some_and(|t| t.unwind.is_some())
}

/// Starts a non-local transfer from the current point.
pub fn begin_unwind(cpu: &mut Cpu, unwind: Unwind) {
    // SAFETY: see `is_unwinding`.
    let Some(thread) = (unsafe { thread_state(cpu) }) else {
        crate::win32::trap::fatal(format_args!("non-local transfer {unwind:?} outside the runtime"))
    };
    if thread.runtime.trace.imports {
        trace::line(thread.id, format_args!("unwind {unwind:x?}"));
    }
    thread.unwind = Some(unwind);
    cpu.ret_addr = NO_RETURN;
}

/// A guest call made from host code (or from a lifted call site): where
/// its return address was pushed and, for lifted callers, which frame and
/// function it belongs to.
#[derive(Clone, Copy, Debug)]
pub struct Site {
    pub ret: u32,
    pub slot: u32,
    /// ESP at entry of the calling lifted function.
    pub entry_esp: Option<u32>,
    /// Entry of the calling lifted function.
    pub function: Option<u32>,
}

/// What the caller of a guest call does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Continue,
    Propagate,
    /// Continue at `cpu.resume_eip` in the calling function.
    Resume,
}

impl Action {
    pub fn code(self) -> i32 {
        (match self {
            Action::Continue => ACTION_CONTINUE,
            Action::Propagate => ACTION_PROPAGATE,
            Action::Resume => ACTION_RESUME,
        }) as i32
    }
}

/// Decides what a call site does after a guest call returned to its host
/// frame without returning to it (see the module documentation).
///
/// # Safety
/// `cpu` must be run by the runtime (its `thread` set).
pub unsafe fn resolve(cpu: &mut Cpu, site: Site) -> Action {
    loop {
        // SAFETY: guaranteed by the caller.
        let Some(thread) = (unsafe { thread_state(cpu) }) else {
            crate::win32::trap::fatal(format_args!("guest return check outside the runtime"))
        };
        if thread.unwind.is_none() {
            if cpu.ret_addr == site.ret {
                return Action::Continue;
            }
            if let Some(fault) = thread.fault.take() {
                seh::raise_fault(cpu, fault);
                continue;
            }
            let record = Unwind::Return { ra: cpu.ret_addr, slot: cpu.ret_slot, regs: cpu.regs, eflags: cpu.eflags };
            begin_unwind(cpu, record);
            continue;
        }
        let runtime = thread.runtime.clone();
        match thread.unwind.unwrap() {
            Unwind::Return { ra, slot, regs, eflags } => {
                if ra == site.ret && slot == site.slot {
                    thread.unwind = None;
                    cpu.regs = regs;
                    cpu.eflags = eflags;
                    cpu.ret_addr = ra;
                    cpu.ret_slot = slot;
                    return Action::Continue;
                }
                if slot < site.slot {
                    // The frame the guest returned into lies below this call
                    // site, so its host frame has already been left.
                    fatal_transfer(cpu, &runtime, format_args!("return to {ra:#010x} (slot {slot:#010x})"), site);
                }
                return Action::Propagate;
            }
            Unwind::Jump { target, regs, eflags } => {
                let esp = regs[ESP];
                if esp > site.slot {
                    let local = site.entry_esp.is_some_and(|entry| esp <= entry)
                        && site.function.is_some_and(|f| runtime.code.can_resume(f, target));
                    if local {
                        thread.unwind = None;
                        cpu.regs = regs;
                        cpu.eflags = eflags;
                        cpu.resume_eip = target;
                        return Action::Resume;
                    }
                    return Action::Propagate;
                }
                // The target frame is below this call site: its host frame
                // is gone (or never existed), so run the target as a call
                // made from here and check where it returns.
                if runtime.code.lookup(target).is_none() {
                    fatal_transfer(cpu, &runtime, format_args!("jump to {target:#010x} (esp {esp:#010x})"), site);
                }
                thread.unwind = None;
                cpu.regs = regs;
                cpu.eflags = eflags;
                cpu.ret_addr = NO_RETURN;
                // SAFETY: the CPU belongs to this thread and runs guest code.
                unsafe { dispatch::xiii_dispatch(cpu, target) };
            }
            Unwind::Exit { .. } => return Action::Propagate,
        }
    }
}

fn fatal_transfer(cpu: &Cpu, runtime: &Runtime, what: std::fmt::Arguments, site: Site) -> ! {
    let at = backtrace::describe(&runtime.process, site.ret);
    let trace = backtrace::guest_backtrace(&runtime.process, cpu.regs[ESP], 16);
    crate::win32::trap::fatal(format_args!(
        "non-local {what} cannot be completed from the call returning to {at} (slot {:#010x})\n{trace}",
        site.slot
    ))
}

/// The guest call could not complete normally: a non-local transfer is
/// passing through, and the host caller must return at once without
/// touching the CPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unwinding;

/// Calls guest code at `target` from host code with `args` (pushed last
/// first) and the [`HOST_RETURN`] return address. Restores ESP to its value
/// before the call, so it serves cdecl and stdcall callees alike, and
/// returns EAX.
///
/// # Safety
/// `cpu` must be run by the runtime on the current thread.
pub unsafe fn call_guest(cpu: &mut Cpu, target: u32, args: &[u32]) -> Result<u32, Unwinding> {
    // SAFETY: guaranteed by the caller.
    let process = unsafe { &*cpu.process.cast::<Process>() };
    let esp0 = cpu.regs[ESP];
    let mut esp = esp0;
    for &arg in args.iter().rev() {
        esp = esp.wrapping_sub(4);
        if process.mem.write_u32(esp, arg).is_err() {
            crate::win32::trap::fatal(format_args!("guest stack overflow at {esp:#010x} calling {target:#010x}"));
        }
    }
    esp = esp.wrapping_sub(4);
    let _ = process.mem.write_u32(esp, HOST_RETURN);
    cpu.regs[ESP] = esp;
    // SAFETY: guaranteed by the caller.
    unsafe { call_pushed(cpu, target) }?;
    cpu.regs[ESP] = esp0;
    Ok(cpu.regs[EAX])
}

/// Runs guest code at `target` as if a guest `call` had just transferred
/// control to it: `[ESP]` already holds [`HOST_RETURN`] with the arguments
/// above it. On success the callee has returned to the host and ESP is
/// past the return address (and past the arguments for stdcall callees).
///
/// # Safety
/// `cpu` must be run by the runtime on the current thread.
pub unsafe fn call_pushed(cpu: &mut Cpu, target: u32) -> Result<(), Unwinding> {
    let slot = cpu.regs[ESP];
    cpu.ret_addr = NO_RETURN;
    // SAFETY: guaranteed by the caller.
    unsafe { dispatch::xiii_dispatch(cpu, target) };
    let site = Site { ret: HOST_RETURN, slot, entry_esp: None, function: None };
    // SAFETY: guaranteed by the caller.
    match unsafe { resolve(cpu, site) } {
        Action::Continue => Ok(()),
        Action::Propagate | Action::Resume => Err(Unwinding),
    }
}
