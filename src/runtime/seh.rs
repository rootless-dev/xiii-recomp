//! Win32 structured exception handling over recompiled code.
//!
//! This is the part of NTDLL's exception dispatcher that 32-bit user code
//! observes: `RaiseException` builds an `EXCEPTION_RECORD` and a `CONTEXT`
//! on the guest stack and walks the `fs:[0]` registration chain, calling
//! each guest handler the way `ExecuteHandler2` does (with a dispatcher
//! registration pushed on top, so that exceptions raised inside handlers are
//! recognized as nested); `RtlUnwind` calls the handlers between the top of
//! the chain and a target frame with `EXCEPTION_UNWINDING` and unlinks
//! them. The C++ runtime (`_CxxThrowException`, `__CxxFrameHandler`) and the
//! SEH runtime (`_except_handler3`) are guest code built on these two.
//!
//! When a handler leaves through a non-local transfer, the dispatcher
//! returns without touching the CPU and the transfer propagates (see
//! [`crate::runtime`]).

use crate::cpu::{Cpu, EAX, EBP, EBX, ECX, EDI, EDX, ESI, ESP, FLAG_DF, GuestFn};
use crate::mem::{Fault, GuestMemory};
use crate::win32::Process;
use crate::win32::abi::{Ctx, cdecl};
use crate::win32::table::{HostFn, HostTable};
use crate::win32::thread::{TEB_EXCEPTION_LIST, TEB_STACK_BASE, TEB_STACK_LIMIT};
use crate::win32::trap::fatal;

use super::{PendingFault, Unwind, Unwinding, backtrace, begin_unwind, call_guest, is_unwinding};

pub const STATUS_BREAKPOINT: u32 = 0x8000_0003;
pub const STATUS_ACCESS_VIOLATION: u32 = 0xC000_0005;
pub const STATUS_ILLEGAL_INSTRUCTION: u32 = 0xC000_001D;
pub const STATUS_UNWIND: u32 = 0xC000_0027;
pub const STATUS_INTEGER_DIVIDE_BY_ZERO: u32 = 0xC000_0094;
pub const STATUS_PRIVILEGED_INSTRUCTION: u32 = 0xC000_0096;
/// The code `_CxxThrowException` raises.
pub const CXX_EXCEPTION: u32 = 0xE06D_7363;

pub const EXCEPTION_NONCONTINUABLE: u32 = 0x01;
pub const EXCEPTION_UNWINDING: u32 = 0x02;
pub const EXCEPTION_EXIT_UNWIND: u32 = 0x04;
pub const EXCEPTION_STACK_INVALID: u32 = 0x08;
pub const EXCEPTION_NESTED_CALL: u32 = 0x10;
const UNWIND_FLAGS: u32 = EXCEPTION_UNWINDING | EXCEPTION_EXIT_UNWIND;

const DISPOSITION_CONTINUE_EXECUTION: u32 = 0;
const DISPOSITION_CONTINUE_SEARCH: u32 = 1;
const DISPOSITION_NESTED_EXCEPTION: u32 = 2;
const DISPOSITION_COLLIDED_UNWIND: u32 = 3;

/// `EXCEPTION_CONTINUE_EXECUTION` from an unhandled-exception filter.
const FILTER_CONTINUE_EXECUTION: u32 = 0xFFFF_FFFF;

const CHAIN_END: u32 = 0xFFFF_FFFF;
const RECORD_SIZE: u32 = 0x50;
const CONTEXT_SIZE: u32 = 0x2CC;
const MAX_PARAMETERS: u32 = 15;
/// `CONTEXT_FULL | CONTEXT_FLOATING_POINT | CONTEXT_DEBUG_REGISTERS |
/// CONTEXT_EXTENDED_REGISTERS` for i386.
const CONTEXT_ALL: u32 = 0x0001_003F;

// CONTEXT field offsets.
const CX_FLAGS: u32 = 0x00;
const CX_FLOAT_CONTROL: u32 = 0x1C;
const CX_FLOAT_STATUS: u32 = 0x20;
const CX_FLOAT_TAG: u32 = 0x24;
const CX_SEG_GS: u32 = 0x8C;
const CX_EDI: u32 = 0x9C;
const CX_EBP: u32 = 0xB4;
const CX_EIP: u32 = 0xB8;
const CX_SEG_CS: u32 = 0xBC;
const CX_EFLAGS: u32 = 0xC0;
const CX_ESP: u32 = 0xC4;
const CX_SEG_SS: u32 = 0xC8;
const CX_MXCSR: u32 = 0xCC + 24;

/// Registers stored from `CX_EDI` upwards, in `CONTEXT` order.
const CONTEXT_REGS: [usize; 6] = [EDI, ESI, EBX, EDX, ECX, EAX];

/// How far below the last known guest stack pointer the dispatcher places
/// its data when the precise one is unknown (host faults).
const FAULT_STACK_MARGIN: u32 = 0x1_0000;

pub fn register(t: &mut HostTable) {
    let raise = HostFn { func: raise_exception as GuestFn, stack_bytes: Some(16) };
    let unwind = HostFn { func: rtl_unwind as GuestFn, stack_bytes: Some(16) };
    t.add("kernel32", "RaiseException", raise);
    t.add("kernel32", "RtlUnwind", unwind);
    t.add("ntdll", "RtlUnwind", unwind);
    t.add("ntdll", NESTED_EXCEPTION_HANDLER, cdecl!(nested_exception_handler));
    t.add("ntdll", NESTED_UNWIND_HANDLER, cdecl!(nested_unwind_handler));
}

/// Handlers of the registrations the dispatcher pushes around guest
/// handler calls (NTDLL's `ExecuteHandler2` frames).
const NESTED_EXCEPTION_HANDLER: &str = "RtlpExceptionHandler";
const NESTED_UNWIND_HANDLER: &str = "RtlpUnwindHandler";

fn nested_exception_handler(ctx: &mut Ctx, record: u32, frame: u32, _context: u32, dispatcher: u32) -> Result<u32, Fault> {
    let mem = ctx.mem();
    if mem.read_u32(record + 4)? & UNWIND_FLAGS != 0 {
        return Ok(DISPOSITION_CONTINUE_SEARCH);
    }
    mem.write_u32(dispatcher, mem.read_u32(frame + 8)?)?;
    Ok(DISPOSITION_NESTED_EXCEPTION)
}

fn nested_unwind_handler(ctx: &mut Ctx, record: u32, frame: u32, _context: u32, dispatcher: u32) -> Result<u32, Fault> {
    let mem = ctx.mem();
    if mem.read_u32(record + 4)? & UNWIND_FLAGS == 0 {
        return Ok(DISPOSITION_CONTINUE_SEARCH);
    }
    mem.write_u32(dispatcher, mem.read_u32(frame + 8)?)?;
    Ok(DISPOSITION_COLLIDED_UNWIND)
}

fn process<'a>(cpu: &Cpu) -> &'a Process {
    // SAFETY: CPUs that run guest code are attached to their process.
    unsafe { &*cpu.process.cast::<Process>() }
}

/// Guest memory the dispatcher works in, below the interrupted code's stack.
#[derive(Clone, Copy)]
struct Scratch {
    record: u32,
    context: u32,
    /// `DispatcherContext` out-parameter of the handlers.
    dispatcher: u32,
    /// The dispatcher's own three-dword registration.
    registration: u32,
    /// `EXCEPTION_POINTERS` for unhandled-exception filters.
    pointers: u32,
    /// Stack pointer for handler calls.
    stack: u32,
}

impl Scratch {
    fn below(top: u32) -> Scratch {
        let base = (top.wrapping_sub(0x400)) & !0xF;
        Scratch {
            record: base,
            context: base + RECORD_SIZE,
            dispatcher: base + RECORD_SIZE + CONTEXT_SIZE,
            registration: base + RECORD_SIZE + CONTEXT_SIZE + 4,
            pointers: base + RECORD_SIZE + CONTEXT_SIZE + 16,
            stack: base - 0x10,
        }
    }
}

fn write_record(mem: &GuestMemory, at: u32, code: u32, flags: u32, address: u32, params: &[u32]) {
    let n = (params.len() as u32).min(MAX_PARAMETERS);
    let mut bytes = vec![0u8; RECORD_SIZE as usize];
    for (i, v) in [code, flags, 0, address, n].into_iter().chain(params.iter().copied().take(n as usize)).enumerate() {
        bytes[4 * i..4 * i + 4].copy_from_slice(&v.to_le_bytes());
    }
    must(mem.write_bytes(at, &bytes));
}

fn write_context(mem: &GuestMemory, at: u32, cpu: &Cpu, eip: u32, esp: u32) {
    let mut bytes = vec![0u8; CONTEXT_SIZE as usize];
    let mut put = |offset: u32, v: u32| bytes[offset as usize..offset as usize + 4].copy_from_slice(&v.to_le_bytes());
    put(CX_FLAGS, CONTEXT_ALL);
    put(CX_FLOAT_CONTROL, 0xFFFF_0000 | u32::from(cpu.fpu_control));
    put(CX_FLOAT_STATUS, 0xFFFF_0000 | u32::from(cpu.fpu_status & !0x3800) | (cpu.fpu_top & 7) << 11);
    put(CX_FLOAT_TAG, 0xFFFF_FFFF);
    put(CX_SEG_GS, 0);
    put(CX_SEG_GS + 4, 0x3B);
    put(CX_SEG_GS + 8, 0x23);
    put(CX_SEG_GS + 12, 0x23);
    for (i, &reg) in CONTEXT_REGS.iter().enumerate() {
        put(CX_EDI + 4 * i as u32, cpu.regs[reg]);
    }
    put(CX_EBP, cpu.regs[EBP]);
    put(CX_EIP, eip);
    put(CX_SEG_CS, 0x1B);
    put(CX_EFLAGS, cpu.eflags | 0x202);
    put(CX_ESP, esp);
    put(CX_SEG_SS, 0x23);
    put(CX_MXCSR, cpu.mxcsr);
    must(mem.write_bytes(at, &bytes));
}

/// Registers, flags and EIP of a guest `CONTEXT`.
fn read_context(mem: &GuestMemory, at: u32) -> ([u32; 8], u32, u32) {
    let r = |offset: u32| must(mem.read_u32(at + offset));
    let mut regs = [0u32; 8];
    for (i, &reg) in CONTEXT_REGS.iter().enumerate() {
        regs[reg] = r(CX_EDI + 4 * i as u32);
    }
    regs[EBP] = r(CX_EBP);
    regs[ESP] = r(CX_ESP);
    (regs, r(CX_EFLAGS), r(CX_EIP))
}

fn must<T>(result: Result<T, Fault>) -> T {
    result.unwrap_or_else(|fault| fatal(format_args!("exception dispatch: {fault}")))
}

/// Calls the handler of registration `frame` with a dispatcher
/// registration (handled by `nested`) pushed on top of the chain.
fn call_handler(cpu: &mut Cpu, scratch: Scratch, frame: u32, nested: u32) -> Result<u32, Unwinding> {
    let process = process(cpu);
    let mem = &process.mem;
    let teb = cpu.fs_base;
    let handler = must(mem.read_u32(frame + 4));
    let head = must(mem.read_u32(teb + TEB_EXCEPTION_LIST));
    must(mem.write_u32(scratch.registration, head));
    must(mem.write_u32(scratch.registration + 4, nested));
    must(mem.write_u32(scratch.registration + 8, frame));
    must(mem.write_u32(teb + TEB_EXCEPTION_LIST, scratch.registration));
    let saved = cpu.regs;
    let saved_flags = cpu.eflags;
    cpu.regs[ESP] = scratch.stack;
    // Handlers run with the direction flag clear, as the ABI requires.
    cpu.eflags &= !FLAG_DF;
    // SAFETY: the CPU runs guest code on this thread.
    let disposition =
        unsafe { call_guest(cpu, handler, &[scratch.record, frame, scratch.context, scratch.dispatcher]) }?;
    let next = must(mem.read_u32(scratch.registration));
    must(mem.write_u32(teb + TEB_EXCEPTION_LIST, next));
    cpu.regs = saved;
    cpu.eflags = saved_flags;
    Ok(disposition)
}

fn nested_handler(process: &Process, name: &str) -> u32 {
    process
        .resolve_import("ntdll", name)
        .unwrap_or_else(|| fatal(format_args!("ntdll!{name} has no stub")))
}

/// Whether `frame` is a plausible registration on the current stack.
fn frame_ok(mem: &GuestMemory, teb: u32, frame: u32) -> bool {
    let base = mem.read_u32(teb + TEB_STACK_BASE).unwrap_or(0);
    let limit = mem.read_u32(teb + TEB_STACK_LIMIT).unwrap_or(0);
    frame & 3 == 0 && frame >= limit && frame.wrapping_add(8) <= base
}

/// `RtlDispatchException`: offers the exception in `scratch` to every
/// handler on the chain. `Ok(true)` when one asks to continue execution.
fn dispatch(cpu: &mut Cpu, scratch: Scratch) -> Result<bool, Unwinding> {
    let process = process(cpu);
    let mem = &process.mem;
    let teb = cpu.fs_base;
    let nested = nested_handler(process, NESTED_EXCEPTION_HANDLER);
    let mut nested_frame = 0;
    let mut frame = must(mem.read_u32(teb + TEB_EXCEPTION_LIST));
    while frame != CHAIN_END {
        let flags_at = scratch.record + 4;
        if !frame_ok(mem, teb, frame) {
            must(mem.write_u32(flags_at, must(mem.read_u32(flags_at)) | EXCEPTION_STACK_INVALID));
            return Ok(false);
        }
        let disposition = call_handler(cpu, scratch, frame, nested)?;
        let mut flags = must(mem.read_u32(flags_at));
        if frame == nested_frame {
            flags &= !EXCEPTION_NESTED_CALL;
            nested_frame = 0;
        }
        match disposition {
            DISPOSITION_CONTINUE_EXECUTION => {
                if flags & EXCEPTION_NONCONTINUABLE != 0 {
                    unhandled_fatal(cpu, scratch, "a handler asked to continue a noncontinuable exception");
                }
                return Ok(true);
            }
            DISPOSITION_CONTINUE_SEARCH => {}
            DISPOSITION_NESTED_EXCEPTION => {
                flags |= EXCEPTION_NESTED_CALL;
                let established = must(mem.read_u32(scratch.dispatcher));
                if established > nested_frame {
                    nested_frame = established;
                }
            }
            other => unhandled_fatal(cpu, scratch, &format!("handler returned invalid disposition {other}")),
        }
        must(mem.write_u32(flags_at, flags));
        frame = must(mem.read_u32(frame));
    }
    Ok(false)
}

/// Raises an exception for the guest and dispatches it. `eip`/`esp` are
/// the context of the raise; `stack_top` is where the dispatcher may start
/// using the guest stack. Returns the context to continue with when a
/// handler asks to continue execution.
fn raise(
    cpu: &mut Cpu,
    code: u32,
    flags: u32,
    params: &[u32],
    eip: u32,
    esp: u32,
    stack_top: u32,
) -> Result<([u32; 8], u32, u32), Unwinding> {
    let process = process(cpu);
    let mem = &process.mem;
    let scratch = Scratch::below(stack_top);
    write_record(mem, scratch.record, code, flags, eip, params);
    write_context(mem, scratch.context, cpu, eip, esp);
    must(mem.write_u32(scratch.pointers, scratch.record));
    must(mem.write_u32(scratch.pointers + 4, scratch.context));
    let trace = trace_enabled(cpu);
    if trace {
        let detail = if code == CXX_EXCEPTION {
            let params: Vec<String> = params.iter().map(|p| format!("{p:#x}")).collect();
            cxx_exception_detail(mem, &params)
        } else {
            String::new()
        };
        super::trace::line(
            thread_id(cpu),
            format_args!(
                "raise {code:#010x} at {}{detail}\n{}",
                backtrace::describe(process, eip),
                backtrace::guest_backtrace(process, esp, 8)
            ),
        );
    }
    if !dispatch(cpu, scratch)? {
        unhandled(cpu, scratch)?;
    }
    Ok(read_context(mem, scratch.context))
}

fn trace_enabled(cpu: &Cpu) -> bool {
    // SAFETY: CPUs running guest code belong to the current thread.
    unsafe { super::thread_state(cpu) }.is_some_and(|t| t.runtime.trace.imports)
}

fn thread_id(cpu: &Cpu) -> u32 {
    // SAFETY: as above.
    unsafe { super::thread_state(cpu) }.map_or(0, |t| t.id)
}

/// No handler took the exception: run the filter registered with
/// `SetUnhandledExceptionFilter`, as `BaseProcessStart` does, then end the
/// process unless the filter continues execution.
fn unhandled(cpu: &mut Cpu, scratch: Scratch) -> Result<(), Unwinding> {
    let process = process(cpu);
    let filter = process.unhandled_filter.load(std::sync::atomic::Ordering::Relaxed);
    if filter != 0 {
        let saved = cpu.regs;
        cpu.regs[ESP] = scratch.stack;
        // SAFETY: the CPU runs guest code on this thread.
        let verdict = unsafe { call_guest(cpu, filter, &[scratch.pointers]) }?;
        cpu.regs = saved;
        if verdict == FILTER_CONTINUE_EXECUTION {
            return Ok(());
        }
    }
    unhandled_fatal(cpu, scratch, "unhandled exception")
}

fn unhandled_fatal(cpu: &Cpu, scratch: Scratch, why: &str) -> ! {
    let process = process(cpu);
    let mem = &process.mem;
    let code = mem.read_u32(scratch.record).unwrap_or(0);
    let address = mem.read_u32(scratch.record + 12).unwrap_or(0);
    let n = mem.read_u32(scratch.record + 16).unwrap_or(0).min(MAX_PARAMETERS);
    let params: Vec<String> =
        (0..n).map(|i| format!("{:#x}", mem.read_u32(scratch.record + 20 + 4 * i).unwrap_or(0))).collect();
    let (regs, _, _) = read_context(mem, scratch.context);
    let detail = if code == CXX_EXCEPTION { cxx_exception_detail(mem, &params) } else { String::new() };
    let engine = backtrace::engine_error(process).map(|e| format!("\nengine error history: {e}")).unwrap_or_default();
    fatal(format_args!(
        "{why}: code {code:#010x} at {} [{}]{detail}\n{}{engine}",
        backtrace::describe(process, address),
        params.join(", "),
        backtrace::guest_backtrace(process, regs[ESP], 24)
    ))
}

/// The thrown type names of a C++ exception record, from its `ThrowInfo`.
fn cxx_exception_detail(mem: &GuestMemory, params: &[String]) -> String {
    let parse = |s: &String| u32::from_str_radix(s.trim_start_matches("0x"), 16).unwrap_or(0);
    let (Some(object), Some(info)) = (params.get(1).map(parse), params.get(2).map(parse)) else {
        return String::new();
    };
    let mut names = Vec::new();
    let types = mem.read_u32(info + 12).unwrap_or(0);
    let count = mem.read_u32(types).unwrap_or(0).min(8);
    for i in 0..count {
        let catchable = mem.read_u32(types + 4 + 4 * i).unwrap_or(0);
        let descriptor = mem.read_u32(catchable + 4).unwrap_or(0);
        if let Ok(name) = mem.read_cstr_max(descriptor + 8, 128) {
            names.push(String::from_utf8_lossy(&name).into_owned());
        }
    }
    format!(" C++ object {object:#010x} of type {}", names.join(" / "))
}

/// Continues guest execution with a context a handler returned: a plain
/// return when it is the call's own return point, a non-local transfer
/// otherwise.
fn continue_with(cpu: &mut Cpu, (regs, eflags, eip): ([u32; 8], u32, u32), ret: u32, slot: u32) {
    if eip == ret && regs[ESP] > slot {
        cpu.regs = regs;
        cpu.eflags = eflags;
        cpu.ret_addr = ret;
        cpu.ret_slot = slot;
    } else {
        begin_unwind(cpu, Unwind::Jump { target: eip, regs, eflags });
    }
}

/// `kernel32!RaiseException(code, flags, count, arguments)`.
unsafe extern "C" fn raise_exception(cpu: *mut Cpu) {
    // SAFETY: called by guest code through the import ABI.
    let cpu = unsafe { &mut *cpu };
    let mem = &process(cpu).mem;
    let esp = cpu.regs[ESP];
    let arg = |i: u32| must(mem.read_u32(esp + 4 + 4 * i));
    let ret = must(mem.read_u32(esp));
    let (code, flags, count, arguments) = (arg(0), arg(1), arg(2), arg(3));
    let count = if arguments == 0 { 0 } else { count.min(MAX_PARAMETERS) };
    let params: Vec<u32> = (0..count).map(|i| must(mem.read_u32(arguments + 4 * i))).collect();
    let after = esp + 4 + 16;
    if let Ok(context) = raise(cpu, code, flags & EXCEPTION_NONCONTINUABLE, &params, ret, after, esp) {
        continue_with(cpu, context, ret, esp);
    }
}

/// `RtlUnwind(target_frame, target_ip, record, return_value)`.
unsafe extern "C" fn rtl_unwind(cpu: *mut Cpu) {
    // SAFETY: called by guest code through the import ABI.
    let cpu = unsafe { &mut *cpu };
    let process = process(cpu);
    let mem = &process.mem;
    let teb = cpu.fs_base;
    let esp = cpu.regs[ESP];
    let arg = |i: u32| must(mem.read_u32(esp + 4 + 4 * i));
    let ret = must(mem.read_u32(esp));
    let (target_frame, target_ip, record_arg, value) = (arg(0), arg(1), arg(2), arg(3));
    let after = esp + 4 + 16;
    let scratch = Scratch::below(esp);
    let record = if record_arg != 0 {
        record_arg
    } else {
        write_record(mem, scratch.record, STATUS_UNWIND, 0, ret, &[]);
        scratch.record
    };
    let mut flags = must(mem.read_u32(record + 4)) | EXCEPTION_UNWINDING;
    if target_frame == 0 {
        flags |= EXCEPTION_EXIT_UNWIND;
    }
    must(mem.write_u32(record + 4, flags));
    let mut regs = cpu.regs;
    regs[ESP] = after;
    regs[EAX] = value;
    let saved = cpu.regs;
    cpu.regs = regs;
    write_context(mem, scratch.context, cpu, target_ip, after);
    cpu.regs = saved;
    let scratch = Scratch { record, ..scratch };
    let nested = nested_handler(process, NESTED_UNWIND_HANDLER);
    let mut frame = must(mem.read_u32(teb + TEB_EXCEPTION_LIST));
    while frame != CHAIN_END && frame != target_frame {
        if target_frame != 0 && target_frame < frame {
            unhandled_fatal(cpu, scratch, &format!("unwind target {target_frame:#010x} is below frame {frame:#010x}"));
        }
        if !frame_ok(mem, teb, frame) {
            unhandled_fatal(cpu, scratch, &format!("bad registration {frame:#010x} while unwinding"));
        }
        let Ok(disposition) = call_handler(cpu, scratch, frame, nested) else { return };
        match disposition {
            DISPOSITION_CONTINUE_SEARCH => {}
            DISPOSITION_COLLIDED_UNWIND => frame = must(mem.read_u32(scratch.dispatcher)),
            other => unhandled_fatal(cpu, scratch, &format!("unwind handler returned disposition {other}")),
        }
        let next = must(mem.read_u32(frame));
        must(mem.write_u32(teb + TEB_EXCEPTION_LIST, next));
        frame = next;
    }
    let (regs, eflags, _) = read_context(mem, scratch.context);
    continue_with(cpu, (regs, eflags, target_ip), ret, esp);
}

/// Raises a fault caught by the signal handler, from the call site whose
/// callee faulted. Guest registers are those last synced to the CPU.
pub fn raise_fault(cpu: &mut Cpu, fault: PendingFault) {
    let process = process(cpu);
    let mem = &process.mem;
    let teb = cpu.fs_base;
    let head = mem.read_u32(teb + TEB_EXCEPTION_LIST).unwrap_or(CHAIN_END);
    let limit = mem.read_u32(teb + TEB_STACK_LIMIT).unwrap_or(0);
    let esp = cpu.regs[ESP];
    // The faulting function may have pushed below the last synced ESP;
    // keep well clear of anything it may still use.
    let lowest = if head != CHAIN_END { esp.min(head) } else { esp };
    let top = lowest.saturating_sub(FAULT_STACK_MARGIN).max(limit + 0x2000);
    let params = match fault.code {
        STATUS_ACCESS_VIOLATION => vec![u32::from(fault.write), fault.address],
        _ => Vec::new(),
    };
    if trace_enabled(cpu) || !quiet_fault(fault) {
        eprintln!(
            "xiii-recomp: guest fault {:#010x} at {} accessing {:#010x}",
            fault.code,
            backtrace::describe(process, fault.eip),
            fault.address
        );
    }
    match raise(cpu, fault.code, 0, &params, fault.eip, esp, top) {
        Err(Unwinding) => {}
        Ok((regs, eflags, eip)) => {
            if eip == fault.eip {
                fatal(format_args!(
                    "a handler continued execution at the faulting instruction {}, which cannot be restarted",
                    backtrace::describe(process, eip)
                ));
            }
            begin_unwind(cpu, Unwind::Jump { target: eip, regs, eflags });
        }
    }
    debug_assert!(is_unwinding(cpu));
}

/// Faults the engine provokes on purpose are not worth a line each.
fn quiet_fault(_fault: PendingFault) -> bool {
    false
}

/// Raises `code` for the instruction at `eip` (divide error, `int3`) from
/// a helper called with all guest state synced. Lifted code returns right
/// after the helper, so execution cannot continue at the instruction.
pub fn raise_from_instruction(cpu: &mut Cpu, code: u32, eip: u32) {
    let esp = cpu.regs[ESP];
    let process = process(cpu);
    match raise(cpu, code, 0, &[], eip, esp, esp) {
        Err(Unwinding) => {}
        Ok((regs, eflags, target)) => {
            if target == eip {
                fatal(format_args!(
                    "exception {code:#010x} at {} was continued, which is not supported",
                    backtrace::describe(process, eip)
                ));
            }
            begin_unwind(cpu, Unwind::Jump { target, regs, eflags });
        }
    }
}
