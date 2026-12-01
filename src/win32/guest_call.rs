//! Calls from host code into guest code.
//!
//! Window procedures, dialog procedures, timer and enumeration callbacks
//! are guest function pointers that host imports must call. A call is laid
//! out on the calling thread's guest stack exactly as a guest `call` would
//! lay it out (arguments pushed right to left, then a return address) and
//! is then run by:
//!
//! - the host function bound at that address, when the pointer is one of
//!   the host import stubs (a class registered with `DefWindowProcA` as its
//!   window procedure, for instance), or
//! - the process's [`GuestInvoker`], which runs recompiled guest code.
//!
//! The runtime that executes guest code installs its invoker with
//! [`Process::set_guest_invoker`]. Tests and host-only tools install a
//! [`ClosureGuest`], which binds Rust closures to fake guest addresses.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use super::Process;
use super::table::HostFn;
use super::trap::fatal;
use super::{abi::Ctx, host_table};
use crate::cpu::{Cpu, EAX, ESP};

/// Who removes the arguments from the stack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallConv {
    /// The callee pops its arguments (`WINAPI`, `CALLBACK`, COM methods).
    Stdcall,
    /// The caller pops the arguments.
    Cdecl,
}

/// Return address pushed for calls made by the host. Guest code never
/// jumps to it: its `ret` returns to the host caller.
pub const HOST_RETURN_ADDRESS: u32 = 0xFFFF_FFF0;

/// Runs guest code on behalf of host imports.
pub trait GuestInvoker: Send + Sync {
    /// Runs the guest function at `addr` on `cpu` as if a guest `call` had
    /// just transferred control to it: `[ESP]` holds the return address
    /// and the arguments follow. Returns when the function executes its
    /// `ret`, with `EAX` (and `EDX`) holding the result. The caller
    /// restores `ESP` afterwards, so both conventions are handled.
    fn invoke(&self, cpu: &mut Cpu, addr: u32);
}

impl Process {
    /// Installs the runner used for guest function pointers.
    pub fn set_guest_invoker(&self, invoker: Arc<dyn GuestInvoker>) {
        *self.guest_invoker.write().unwrap() = Some(invoker);
    }

    pub fn guest_invoker(&self) -> Option<Arc<dyn GuestInvoker>> {
        self.guest_invoker.read().unwrap().clone()
    }
}

/// Calls the function at guest address `addr` with 32-bit `args` and
/// returns `EAX`. `ESP` is the same afterwards whatever the callee popped.
/// When the callee leaves through a non-local transfer, returns 0 with the
/// CPU untouched; the calling import must then return without further
/// guest calls (later calls are skipped).
pub fn call(process: &Process, cpu: &mut Cpu, addr: u32, args: &[u32], conv: CallConv) -> u32 {
    // An earlier guest call of the same import left through a non-local
    // transfer (a C++ exception thrown out of a window procedure, say): the
    // CPU belongs to the transfer until the import has returned.
    if crate::runtime::is_unwinding(cpu) {
        return 0;
    }
    let esp0 = cpu.regs[ESP];
    let esp = esp0.wrapping_sub(4 * (args.len() as u32 + 1));
    let mut frame = Vec::with_capacity(4 * (args.len() + 1));
    frame.extend_from_slice(&HOST_RETURN_ADDRESS.to_le_bytes());
    for arg in args {
        frame.extend_from_slice(&arg.to_le_bytes());
    }
    if let Err(fault) = process.mem.write_bytes(esp, &frame) {
        fatal(format_args!("calling guest function {addr:#010x}: stack write failed: {fault}"));
    }
    cpu.regs[ESP] = esp;
    if let Some(f) = process.host_fn_at(addr) {
        unsafe { f(cpu) };
    } else if let Some(invoker) = process.guest_invoker() {
        invoker.invoke(cpu, addr);
    } else {
        fatal(format_args!("guest function {addr:#010x} called from the host, but no guest invoker is installed"));
    }
    if crate::runtime::is_unwinding(cpu) {
        return 0;
    }
    let expected = match conv {
        CallConv::Stdcall => esp0,
        CallConv::Cdecl => esp0.wrapping_sub(4 * args.len() as u32),
    };
    if cpu.regs[ESP] != expected && cpu.regs[ESP] != esp0 {
        eprintln!(
            "xiii-recomp: guest function {addr:#010x} left ESP at {:#x}, expected {expected:#x} ({conv:?}, {} args)",
            cpu.regs[ESP],
            args.len()
        );
    }
    cpu.regs[ESP] = esp0;
    cpu.regs[EAX]
}

/// Calls a host import implementation with `args`, honouring its
/// convention. Used by host code that drives imports directly.
pub fn call_host(cpu: &mut Cpu, f: HostFn, args: &[u32]) -> u32 {
    let process = unsafe { &*cpu.process.cast::<Process>() };
    let esp0 = cpu.regs[ESP];
    let esp = esp0.wrapping_sub(4 * (args.len() as u32 + 1));
    let mut frame = Vec::with_capacity(4 * (args.len() + 1));
    frame.extend_from_slice(&HOST_RETURN_ADDRESS.to_le_bytes());
    for arg in args {
        frame.extend_from_slice(&arg.to_le_bytes());
    }
    if let Err(fault) = process.mem.write_bytes(esp, &frame) {
        fatal(format_args!("calling a host import: stack write failed: {fault}"));
    }
    cpu.regs[ESP] = esp;
    unsafe { (f.func)(cpu) };
    cpu.regs[ESP] = esp0;
    cpu.regs[EAX]
}

/// Calls `dll!symbol` from host code; panics when it is not implemented.
pub fn call_import(cpu: &mut Cpu, dll: &str, symbol: &str, args: &[u32]) -> u32 {
    let f = host_table().get(dll, symbol).unwrap_or_else(|| panic!("{dll}!{symbol} is not implemented"));
    call_host(cpu, f, args)
}

impl Ctx<'_> {
    /// Calls the guest function at `addr` from inside an import.
    pub fn call_guest(&mut self, addr: u32, args: &[u32], conv: CallConv) -> u32 {
        call(self.process, self.cpu, addr, args, conv)
    }

    /// Reserves `size` bytes (rounded to 4) on the guest stack below the
    /// current `ESP`, runs `f` with their address, then releases them.
    /// Structures passed by pointer to callbacks live there, as they do on
    /// the caller's stack in Windows.
    pub fn with_stack_bytes<R>(&mut self, size: u32, f: impl FnOnce(&mut Self, u32) -> R) -> R {
        let esp0 = self.cpu.regs[ESP];
        let addr = esp0.wrapping_sub(size.next_multiple_of(4)) & !3;
        self.cpu.regs[ESP] = addr;
        let result = f(self, addr);
        self.cpu.regs[ESP] = esp0;
        result
    }
}

/// A guest function implemented by a Rust closure: receives the calling
/// CPU and the stack arguments, returns `EAX`.
pub type GuestClosure = Arc<dyn Fn(&mut Cpu, &[u32]) -> u32 + Send + Sync>;

/// A [`GuestInvoker`] whose guest functions are Rust closures bound to
/// fake guest addresses. Stands in for recompiled code in tests and in the
/// `window-test` tool.
#[derive(Default)]
pub struct ClosureGuest {
    functions: Mutex<HashMap<u32, (usize, CallConv, GuestClosure)>>,
}

impl ClosureGuest {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Binds `f`, taking `arg_count` stack arguments, to guest address
    /// `addr`.
    pub fn bind(&self, addr: u32, arg_count: usize, conv: CallConv, f: impl Fn(&mut Cpu, &[u32]) -> u32 + Send + Sync + 'static) {
        self.functions.lock().unwrap().insert(addr, (arg_count, conv, Arc::new(f)));
    }
}

impl GuestInvoker for ClosureGuest {
    fn invoke(&self, cpu: &mut Cpu, addr: u32) {
        let Some((count, conv, f)) = self.functions.lock().unwrap().get(&addr).cloned() else {
            fatal(format_args!("no closure bound at guest address {addr:#010x}"));
        };
        let process = unsafe { &*cpu.process.cast::<Process>() };
        let esp = cpu.regs[ESP];
        let args: Vec<u32> =
            (0..count as u32).map(|i| process.mem.read_u32(esp + 4 + 4 * i).unwrap_or(0)).collect();
        // The closure runs with ESP still pointing at the return address,
        // like a guest prologue would.
        let result = f(cpu, &args);
        cpu.regs[EAX] = result;
        cpu.regs[ESP] = esp + 4 + if conv == CallConv::Stdcall { 4 * count as u32 } else { 0 };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win32::testing::TestEnv;

    #[test]
    fn host_stub_and_closure_calls() {
        let mut env = TestEnv::new();
        let guest = ClosureGuest::new();
        guest.bind(0x7100_0000, 2, CallConv::Stdcall, |_, args| args[0] * 10 + args[1]);
        guest.bind(0x7100_0010, 1, CallConv::Cdecl, |cpu, args| {
            // A guest function that calls back into an import.
            call_import(cpu, "kernel32", "GetTickCount", &[]);
            args[0] + 1
        });
        env.process.set_guest_invoker(guest);
        let esp = env.cpu.regs[ESP];
        let process = env.process.clone();
        assert_eq!(call(&process, &mut env.cpu, 0x7100_0000, &[4, 2], CallConv::Stdcall), 42);
        assert_eq!(env.cpu.regs[ESP], esp);
        assert_eq!(call(&process, &mut env.cpu, 0x7100_0010, &[7], CallConv::Cdecl), 8);
        assert_eq!(env.cpu.regs[ESP], esp);
        // A host stub address runs the host implementation directly.
        let stub = process.resolve_import("kernel32", "GetCurrentProcessId").unwrap();
        let pid = env.call("kernel32", "GetCurrentProcessId", &[]);
        let esp = env.cpu.regs[ESP];
        assert_eq!(call(&process, &mut env.cpu, stub, &[], CallConv::Stdcall), pid);
        assert_eq!(env.cpu.regs[ESP], esp);
    }
}
