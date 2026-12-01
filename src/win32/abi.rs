//! Marshalling between the guest stack and host import implementations.
//!
//! An import is written as a plain Rust function whose first parameter is
//! `&mut Ctx` and whose other parameters are the Win32 arguments in
//! declaration order:
//!
//! ```ignore
//! fn get_tick_count(ctx: &mut Ctx) -> u32 { ... }
//! fn heap_alloc(ctx: &mut Ctx, heap: u32, flags: u32, size: u32) -> u32 { ... }
//! table.add("kernel32", "GetTickCount", stdcall!(get_tick_count));
//! ```
//!
//! `stdcall!` and `cdecl!` turn such a function into a `GuestFn`. The
//! number of stack slots is derived from the parameter types (`u64`/`i64`
//! take two), the result is stored in `EAX` (or `EDX:EAX`), and the
//! adapter pops the return address and, for stdcall, the arguments.
//! Returning `Result<T, Fault>` lets implementations use `?` on guest
//! memory accesses; a fault there is fatal, like an access violation inside
//! a system DLL.

use std::panic::{AssertUnwindSafe, catch_unwind};

use super::Process;
use super::trap::fatal;
use crate::cpu::{Cpu, EAX, EDX, ESP};
use crate::mem::{Fault, GuestMemory};

/// Most stack slots any import takes.
pub const MAX_SLOTS: usize = 16;

/// What an import implementation sees of the calling guest thread.
pub struct Ctx<'a> {
    pub cpu: &'a mut Cpu,
    pub process: &'a Process,
    /// Rust name of the running implementation, for diagnostics.
    pub name: &'static str,
}

impl<'a> Ctx<'a> {
    /// # Safety
    /// `cpu` must be valid and its `process` pointer set.
    pub unsafe fn from_raw(cpu: *mut Cpu, name: &'static str) -> Ctx<'a> {
        let cpu = unsafe { &mut *cpu };
        if cpu.process.is_null() {
            fatal(format_args!("{name}: Cpu has no process attached"));
        }
        let process = unsafe { &*cpu.process.cast::<Process>() };
        Ctx { cpu, process, name }
    }

    pub fn mem(&self) -> &'a GuestMemory {
        &self.process.mem
    }

    /// Guest address the import returns to.
    pub fn return_address(&self) -> u32 {
        self.mem().read_u32(self.cpu.regs[ESP]).unwrap_or(0)
    }

    /// Raw 32-bit stack argument `index` (0 is the first argument).
    pub fn stack_arg(&self, index: u32) -> Result<u32, Fault> {
        self.mem().read_u32(self.cpu.regs[ESP].wrapping_add(4 + index * 4))
    }

    pub fn teb(&self) -> u32 {
        self.cpu.fs_base
    }

    pub fn thread_id(&self) -> u32 {
        super::thread::teb_thread_id(self.mem(), self.teb())
    }

    pub fn last_error(&self) -> u32 {
        super::thread::teb_last_error(self.mem(), self.teb())
    }

    pub fn set_last_error(&mut self, code: u32) {
        super::thread::set_teb_last_error(self.mem(), self.teb(), code);
    }

    /// Sets the last error and returns `value`, for one-line failure paths.
    pub fn fail<T>(&mut self, code: u32, value: T) -> T {
        self.set_last_error(code);
        value
    }
}

/// A Win32 argument decoded from consecutive 32-bit stack slots.
pub trait Arg: Sized {
    const SLOTS: usize = 1;
    fn decode(slots: &[u32]) -> Self;
}

impl Arg for u32 {
    fn decode(slots: &[u32]) -> Self {
        slots[0]
    }
}

impl Arg for i32 {
    fn decode(slots: &[u32]) -> Self {
        slots[0] as i32
    }
}

impl Arg for u16 {
    fn decode(slots: &[u32]) -> Self {
        slots[0] as u16
    }
}

impl Arg for u8 {
    fn decode(slots: &[u32]) -> Self {
        slots[0] as u8
    }
}

impl Arg for bool {
    fn decode(slots: &[u32]) -> Self {
        slots[0] != 0
    }
}

impl Arg for f32 {
    fn decode(slots: &[u32]) -> Self {
        f32::from_bits(slots[0])
    }
}

impl Arg for u64 {
    const SLOTS: usize = 2;
    fn decode(slots: &[u32]) -> Self {
        u64::from(slots[0]) | u64::from(slots[1]) << 32
    }
}

impl Arg for i64 {
    const SLOTS: usize = 2;
    fn decode(slots: &[u32]) -> Self {
        u64::decode(slots) as i64
    }
}

impl Arg for f64 {
    const SLOTS: usize = 2;
    fn decode(slots: &[u32]) -> Self {
        f64::from_bits(u64::decode(slots))
    }
}

/// A Win32 result stored into the guest registers.
pub trait Ret {
    fn encode(self, ctx: &mut Ctx);
}

impl Ret for () {
    fn encode(self, _: &mut Ctx) {}
}

impl Ret for u32 {
    fn encode(self, ctx: &mut Ctx) {
        ctx.cpu.regs[EAX] = self;
    }
}

impl Ret for i32 {
    fn encode(self, ctx: &mut Ctx) {
        ctx.cpu.regs[EAX] = self as u32;
    }
}

impl Ret for bool {
    fn encode(self, ctx: &mut Ctx) {
        ctx.cpu.regs[EAX] = u32::from(self);
    }
}

impl Ret for u64 {
    fn encode(self, ctx: &mut Ctx) {
        ctx.cpu.regs[EAX] = self as u32;
        ctx.cpu.regs[EDX] = (self >> 32) as u32;
    }
}

impl Ret for i64 {
    fn encode(self, ctx: &mut Ctx) {
        (self as u64).encode(ctx);
    }
}

impl<T: Ret> Ret for Result<T, Fault> {
    fn encode(self, ctx: &mut Ctx) {
        match self {
            Ok(value) => value.encode(ctx),
            Err(fault) => fatal(format_args!(
                "{}: {fault} (called from {:#010x})",
                ctx.name,
                ctx.return_address()
            )),
        }
    }
}

/// A Rust function usable as an import implementation.
pub trait Handler<Args>: Copy + 'static {
    const SLOTS: usize;
    fn invoke(self, ctx: &mut Ctx, slots: &[u32]);
}

macro_rules! impl_handler {
    ($($arg:ident),*) => {
        impl<F, R, $($arg),*> Handler<($($arg,)*)> for F
        where
            F: Fn(&mut Ctx, $($arg),*) -> R + Copy + 'static,
            R: Ret,
            $($arg: Arg),*
        {
            const SLOTS: usize = 0 $(+ $arg::SLOTS)*;

            #[allow(non_snake_case, unused_mut, unused_variables, unused_assignments)]
            fn invoke(self, ctx: &mut Ctx, slots: &[u32]) {
                let mut at = 0;
                $(
                    let $arg = $arg::decode(&slots[at..]);
                    at += $arg::SLOTS;
                )*
                let result = self(ctx, $($arg),*);
                if !crate::runtime::is_unwinding(ctx.cpu) {
                    result.encode(ctx);
                }
            }
        }
    };
}

impl_handler!();
impl_handler!(A1);
impl_handler!(A1, A2);
impl_handler!(A1, A2, A3);
impl_handler!(A1, A2, A3, A4);
impl_handler!(A1, A2, A3, A4, A5);
impl_handler!(A1, A2, A3, A4, A5, A6);
impl_handler!(A1, A2, A3, A4, A5, A6, A7);
impl_handler!(A1, A2, A3, A4, A5, A6, A7, A8);
impl_handler!(A1, A2, A3, A4, A5, A6, A7, A8, A9);
impl_handler!(A1, A2, A3, A4, A5, A6, A7, A8, A9, A10);
impl_handler!(A1, A2, A3, A4, A5, A6, A7, A8, A9, A10, A11);
impl_handler!(A1, A2, A3, A4, A5, A6, A7, A8, A9, A10, A11, A12);
impl_handler!(A1, A2, A3, A4, A5, A6, A7, A8, A9, A10, A11, A12, A13);
impl_handler!(A1, A2, A3, A4, A5, A6, A7, A8, A9, A10, A11, A12, A13, A14);

/// Runs `f` as the import called by `cpu`. `stdcall` selects whether the
/// arguments are popped together with the return address.
///
/// # Safety
/// `cpu` must be valid and attached to a process.
pub unsafe fn enter<F: Handler<A>, A>(cpu: *mut Cpu, f: F, name: &'static str, stdcall: bool) {
    const { assert!(F::SLOTS <= MAX_SLOTS) };
    let mut ctx = unsafe { Ctx::from_raw(cpu, name) };
    let esp = ctx.cpu.regs[ESP];
    let mut slots = [0u32; MAX_SLOTS];
    for (i, slot) in slots.iter_mut().enumerate().take(F::SLOTS) {
        let addr = esp.wrapping_add(4 + 4 * i as u32);
        *slot = ctx
            .mem()
            .read_u32(addr)
            .unwrap_or_else(|fault| fatal(format_args!("{name}: reading arguments: {fault}")));
    }
    let outcome = catch_unwind(AssertUnwindSafe(|| f.invoke(&mut ctx, &slots[..F::SLOTS])));
    if let Err(panic) = outcome {
        let message = panic
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| panic.downcast_ref::<&str>().copied())
            .unwrap_or("non-string panic");
        fatal(format_args!("{name} panicked: {message}"));
    }
    // A guest call made by the implementation left through a non-local
    // transfer: the CPU belongs to the transfer now.
    if crate::runtime::is_unwinding(ctx.cpu) {
        return;
    }
    let popped = if stdcall { 4 + 4 * F::SLOTS as u32 } else { 4 };
    ctx.cpu.ret_addr = ctx.mem().read_u32(esp).unwrap_or(0);
    ctx.cpu.ret_slot = esp;
    ctx.cpu.regs[ESP] = esp.wrapping_add(popped);
}

/// Returns from a host import written as a raw `GuestFn` (without the
/// `stdcall!`/`cdecl!` adapters): records the return in `Cpu::ret_addr` and
/// `Cpu::ret_slot`, as every return to guest code must (the lifted caller
/// checks them), then pops the return address and `arg_bytes` of arguments.
pub fn return_to_guest(cpu: &mut Cpu, mem: &GuestMemory, arg_bytes: u32) {
    let esp = cpu.regs[ESP];
    cpu.ret_addr = mem.read_u32(esp).unwrap_or(0);
    cpu.ret_slot = esp;
    cpu.regs[ESP] = esp.wrapping_add(4 + arg_bytes);
}

/// Number of stack bytes a stdcall implementation pops besides the return
/// address.
pub fn stack_bytes<F: Handler<A>, A>(_: F) -> u32 {
    4 * F::SLOTS as u32
}

/// Wraps a Rust implementation as a stdcall `GuestFn` (callee pops args).
macro_rules! stdcall {
    ($f:path) => {{
        unsafe extern "C" fn entry(cpu: *mut $crate::cpu::Cpu) {
            unsafe { $crate::win32::abi::enter(cpu, $f, stringify!($f), true) }
        }
        $crate::win32::table::HostFn {
            func: entry as $crate::cpu::GuestFn,
            stack_bytes: Some($crate::win32::abi::stack_bytes($f)),
        }
    }};
}

/// Wraps a Rust implementation as a cdecl `GuestFn` (caller pops args),
/// for exports such as `wsprintfA` whose callers clean the stack.
#[allow(unused_macros)]
macro_rules! cdecl {
    ($f:path) => {{
        unsafe extern "C" fn entry(cpu: *mut $crate::cpu::Cpu) {
            unsafe { $crate::win32::abi::enter(cpu, $f, stringify!($f), false) }
        }
        $crate::win32::table::HostFn { func: entry as $crate::cpu::GuestFn, stack_bytes: None }
    }};
}

#[allow(unused_imports)]
pub(crate) use cdecl;
pub(crate) use stdcall;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win32::testing::{RETURN_SENTINEL, TestEnv};

    fn add3(_: &mut Ctx, a: u32, b: i32, c: u8) -> u32 {
        a.wrapping_add(b as u32).wrapping_add(u32::from(c))
    }

    fn wide(_: &mut Ctx, a: u64, flag: bool) -> u64 {
        if flag { a << 4 } else { a }
    }

    fn faulting(ctx: &mut Ctx, ptr: u32) -> Result<u32, Fault> {
        ctx.mem().read_u32(ptr)
    }

    fn run(env: &mut TestEnv, f: crate::win32::table::HostFn, args: &[u32]) -> (u32, u32) {
        env.push_call(args, RETURN_SENTINEL);
        let esp = env.cpu.regs[ESP];
        unsafe { (f.func)(&mut *env.cpu) };
        (env.cpu.regs[EAX], env.cpu.regs[ESP] - esp)
    }

    #[test]
    fn stdcall_and_cdecl_cleanup() {
        let mut env = TestEnv::new();
        let s = stdcall!(add3);
        assert_eq!(s.stack_bytes, Some(12));
        assert_eq!(run(&mut env, s, &[10, -3i32 as u32, 0x1ff]), (10 - 3 + 0xff, 16));
        let c = cdecl!(add3);
        assert_eq!(c.stack_bytes, None);
        assert_eq!(run(&mut env, c, &[1, 2, 3]), (6, 4));
    }

    #[test]
    fn sixty_four_bit_arguments_and_results() {
        let mut env = TestEnv::new();
        let f = stdcall!(wide);
        assert_eq!(f.stack_bytes, Some(12));
        let (eax, popped) = run(&mut env, f, &[0x8000_0001, 0x1, 1]);
        assert_eq!(popped, 16);
        assert_eq!(eax, 0x0000_0010);
        assert_eq!(env.cpu.regs[EDX], 0x18);
    }

    #[test]
    fn ok_results_pass_through() {
        let mut env = TestEnv::new();
        let cell = env.alloc(4);
        env.mem().write_u32(cell, 99).unwrap();
        assert_eq!(run(&mut env, stdcall!(faulting), &[cell]), (99, 8));
    }
}
