//! The runtime's implementations of the helpers lifted code calls.

use crate::cpu::{Cpu, ESP};
use crate::lift::helpers::{self, JumpKind};
use crate::win32::trap::fatal;

use super::{Runtime, Site, Unwind, backtrace, begin_unwind, resolve, seh, thread_state};

/// Helper symbols the runtime provides to lifted code.
pub fn symbols() -> Vec<(&'static str, *const u8)> {
    vec![
        (helpers::DISPATCH.name, xiii_dispatch as *const u8),
        (helpers::RETURNED.name, xiii_returned as *const u8),
        (helpers::JUMP.name, xiii_jump as *const u8),
        (helpers::UNIMPLEMENTED.name, xiii_unimplemented_instruction as *const u8),
        (helpers::DIVIDE_ERROR.name, xiii_divide_error as *const u8),
        (helpers::INTERRUPT.name, xiii_interrupt as *const u8),
    ]
}

fn runtime<'a>(cpu: &Cpu) -> &'a Runtime {
    // SAFETY: lifted code only runs on CPUs set up by the runner.
    match unsafe { thread_state(cpu) } {
        Some(thread) => {
            // SAFETY: the runtime outlives every thread it runs.
            unsafe { &*std::sync::Arc::as_ptr(&thread.runtime) }
        }
        None => fatal("lifted code is running on a CPU without runtime state"),
    }
}

/// Runs the guest code at `target` as a call: a lifted function, or the
/// host function behind an import stub.
///
/// # Safety
/// `cpu` must be a runtime CPU whose stack holds the return address.
pub unsafe extern "C" fn xiii_dispatch(cpu: *mut Cpu, target: u32) {
    // SAFETY: guaranteed by the caller.
    let cpu_ref = unsafe { &mut *cpu };
    let rt = runtime(cpu_ref);
    if let Some(f) = rt.code.lookup(target) {
        if rt.trace.calls {
            rt.trace.guest_call(cpu_ref, target);
        }
        if let Some(log) = &rt.log
            && log.is_serialize(cpu_ref, &rt.process.mem, target)
        {
            echo_log_line(cpu_ref, rt);
        }
        // SAFETY: lifted functions follow the guest ABI.
        unsafe { f(cpu) };
        return;
    }
    if let Some(fake) = rt.fakes.get(&target) {
        fake_import(cpu_ref, rt, fake);
        return;
    }
    if let Some(f) = rt.process.host_fn_at(target) {
        // Host calls are where a suspended thread stops (`SuspendThread`).
        rt.process.stop_if_suspended(cpu_ref.fs_base);
        if rt.trace.imports {
            rt.trace.host_call(cpu_ref, target, f);
        } else {
            // SAFETY: host imports follow the guest ABI.
            unsafe { f(cpu) };
        }
        // SAFETY: the host function has returned and no longer uses the CPU.
        rt.process.stop_if_suspended(unsafe { (*cpu).fs_base });
        return;
    }
    match super::dynamic::lift_at(rt, target) {
        // SAFETY: lifted functions follow the guest ABI.
        Ok(f) => unsafe { f(cpu) },
        Err(error) => unknown_target(cpu_ref, rt, target, &error),
    }
}

/// Prints the text the engine is logging: `Serialize(const char* text,
/// EName event)` is about to run with `this` in ECX.
fn echo_log_line(cpu: &Cpu, rt: &Runtime) {
    let mem = &rt.process.mem;
    let esp = cpu.regs[ESP];
    let Ok(text) = mem.read_u32(esp + 4).and_then(|p| mem.read_cstr_max(p, 4096)) else { return };
    let text = crate::win32::text::ansi_to_string(&text);
    let mut out = std::io::stdout().lock();
    let _ = std::io::Write::write_fmt(&mut out, format_args!("[log] {}\n", text.trim_end()));
}

/// Returns the configured value from a `--fake-import`, saying so the
/// first few times.
fn fake_import(cpu: &mut Cpu, rt: &Runtime, fake: &super::FakeImport) {
    let esp = cpu.regs[ESP];
    let ret = rt.process.mem.read_u32(esp).unwrap_or(0);
    let n = fake.calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if n < 8 || rt.trace.imports {
        let args: Vec<String> = (0..fake.arg_bytes / 4)
            .map(|i| format!("{:#x}", rt.process.mem.read_u32(esp + 4 + 4 * i).unwrap_or(0)))
            .collect();
        eprintln!(
            "xiii-recomp: FAKE {}({}) -> {:#x} (from {})",
            fake.name,
            args.join(", "),
            fake.value,
            backtrace::describe(&rt.process, ret)
        );
    }
    cpu.regs[crate::cpu::EAX] = fake.value;
    crate::win32::abi::return_to_guest(cpu, &rt.process.mem, fake.arg_bytes);
}

fn unknown_target(cpu: &Cpu, rt: &Runtime, target: u32, error: &anyhow::Error) -> ! {
    let esp = cpu.regs[ESP];
    let ret = rt.process.mem.read_u32(esp).unwrap_or(0);
    let what = match rt.process.loader.read().unwrap().module_containing(target) {
        Some(m) if !m.host => "no lifted function starts there".to_string(),
        Some(_) => "inside a system DLL pseudo-module".to_string(),
        None => format!("not in any module: {error:#}"),
    };
    fatal(format_args!(
        "call or jump to {} ({what}), returning to {}\n{}",
        backtrace::describe(&rt.process, target),
        backtrace::describe(&rt.process, ret),
        backtrace::guest_backtrace(&rt.process, esp, 24)
    ))
}

/// # Safety
/// `cpu` must be a runtime CPU.
pub unsafe extern "C" fn xiii_returned(cpu: *mut Cpu, ret: u32, slot: u32, entry_esp: u32, function: u32) -> i32 {
    // SAFETY: guaranteed by the caller.
    let cpu = unsafe { &mut *cpu };
    let site = Site { ret, slot, entry_esp: Some(entry_esp), function: Some(function) };
    // SAFETY: guaranteed by the caller.
    unsafe { resolve(cpu, site) }.code()
}

/// # Safety
/// `cpu` must be a runtime CPU with all state synced.
pub unsafe extern "C" fn xiii_jump(cpu: *mut Cpu, target: u32, entry_esp: u32) -> i32 {
    // SAFETY: guaranteed by the caller.
    let cpu = unsafe { &mut *cpu };
    // SAFETY: the stack of a running guest thread is mapped.
    match unsafe { helpers::classify_jump(cpu, target, entry_esp) } {
        JumpKind::TailCall => 1,
        JumpKind::Return => {
            cpu.ret_addr = target;
            cpu.ret_slot = entry_esp;
            0
        }
        JumpKind::NonLocal => {
            begin_unwind(cpu, Unwind::Jump { target, regs: cpu.regs, eflags: cpu.eflags });
            0
        }
    }
}

/// # Safety
/// `cpu` must be a runtime CPU with all state synced.
pub unsafe extern "C" fn xiii_unimplemented_instruction(cpu: *mut Cpu, eip: u32) {
    // SAFETY: guaranteed by the caller.
    let cpu = unsafe { &*cpu };
    let rt = runtime(cpu);
    let bytes = rt.process.mem.read_bytes(eip, 16).unwrap_or_default();
    let decoded = iced_x86::Decoder::with_ip(32, &bytes, u64::from(eip), iced_x86::DecoderOptions::NONE).decode();
    let mut text = String::new();
    iced_x86::Formatter::format(&mut iced_x86::IntelFormatter::new(), &decoded, &mut text);
    fatal(format_args!(
        "unimplemented instruction `{text}` at {}\n{}",
        backtrace::describe(&rt.process, eip),
        backtrace::guest_backtrace(&rt.process, cpu.regs[ESP], 24)
    ))
}

/// `div`/`idiv` fault: raised as a guest exception. The lifted function
/// returns right after this helper, so the exception must not continue.
///
/// # Safety
/// `cpu` must be a runtime CPU with all state synced.
pub unsafe extern "C" fn xiii_divide_error(cpu: *mut Cpu, eip: u32) {
    // SAFETY: guaranteed by the caller.
    let cpu = unsafe { &mut *cpu };
    seh::raise_from_instruction(cpu, seh::STATUS_INTEGER_DIVIDE_BY_ZERO, eip);
}

/// `int3`, `int n`, `ud2`, `hlt` and undecodable bytes.
///
/// # Safety
/// `cpu` must be a runtime CPU with all state synced.
pub unsafe extern "C" fn xiii_interrupt(cpu: *mut Cpu, eip: u32, vector: u32) {
    // SAFETY: guaranteed by the caller.
    let cpu = unsafe { &mut *cpu };
    let code = match vector {
        3 => seh::STATUS_BREAKPOINT,
        6 => seh::STATUS_ILLEGAL_INSTRUCTION,
        _ => seh::STATUS_PRIVILEGED_INSTRUCTION,
    };
    seh::raise_from_instruction(cpu, code, eip);
}
