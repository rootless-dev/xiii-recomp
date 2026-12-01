//! Guest CPU state shared by recompiled code and the host runtime.
//!
//! # Recompiled function ABI
//!
//! Every recompiled guest function is a host function
//! `extern "C" fn(cpu: *mut Cpu)`. On entry `cpu.regs[ESP]` points at the
//! guest return address, exactly as after an x86 `call`. A guest `ret`
//! pops that address (plus any `ret imm16` bytes) and returns to the host
//! caller. A guest `call` pushes the guest return address on the guest
//! stack and then calls the host function of the target.
//!
//! Host-implemented imports use the same signature: they read their
//! arguments from the guest stack, write the result to `EAX` and pop the
//! return address (and, for stdcall, the arguments) before returning.
//!
//! Every return, guest or host, records the popped return address in
//! `ret_addr` and the slot it came from in `ret_slot`. Guest code can leave
//! a function without returning to its caller (C++ `catch` continuations,
//! `longjmp`, SEH `__except` blocks); the caller detects that because
//! `ret_addr` is not its own return address and asks the runtime what to do.
//!
//! Guest memory is one contiguous host mapping; guest address `a` lives at
//! host address `cpu.mem_base + a`.

pub const EAX: usize = 0;
pub const ECX: usize = 1;
pub const EDX: usize = 2;
pub const EBX: usize = 3;
pub const ESP: usize = 4;
pub const EBP: usize = 5;
pub const ESI: usize = 6;
pub const EDI: usize = 7;

// EFLAGS bits, for host code that inspects or builds guest flags.
#[allow(dead_code)]
pub const FLAG_CF: u32 = 1 << 0;
#[allow(dead_code)]
pub const FLAG_PF: u32 = 1 << 2;
#[allow(dead_code)]
pub const FLAG_AF: u32 = 1 << 4;
#[allow(dead_code)]
pub const FLAG_ZF: u32 = 1 << 6;
#[allow(dead_code)]
pub const FLAG_SF: u32 = 1 << 7;
pub const FLAG_DF: u32 = 1 << 10;
#[allow(dead_code)]
pub const FLAG_OF: u32 = 1 << 11;

#[repr(C)]
pub struct Cpu {
    /// General registers in x86 encoding order (see the index constants).
    pub regs: [u32; 8],
    /// Arithmetic and direction flags, in their EFLAGS bit positions.
    pub eflags: u32,
    /// Guest address of the thread's TEB (`fs:[0]` reads `fs_base + 0`).
    pub fs_base: u32,
    /// Host address of guest address 0.
    pub mem_base: *mut u8,
    /// x87 registers by physical index; `ST(i)` is `fpu[(fpu_top + i) & 7]`.
    /// Precision is 64-bit, not the 80-bit of real hardware.
    pub fpu: [f64; 8],
    pub fpu_top: u32,
    pub fpu_control: u16,
    pub fpu_status: u16,
    /// One bit per physical x87 register, set when the register is in use.
    pub fpu_tags: u8,
    pub mxcsr: u32,
    pub mm: [u64; 8],
    pub xmm: [[u8; 16]; 8],
    /// Host process state (`win32::Process`) that host imports run against;
    /// null until the runtime attaches the CPU to a process.
    pub process: *const std::ffi::c_void,
    /// Return address popped by the last guest `ret` or host import return.
    /// A lifted call site compares it with its own return address to tell a
    /// normal return from a non-local transfer (see `crate::runtime`).
    pub ret_addr: u32,
    /// Guest stack address that return address was popped from.
    pub ret_slot: u32,
    /// Guest address a lifted function continues at when the runtime asks
    /// it to resume one of its blocks.
    pub resume_eip: u32,
    /// Per-thread runtime state (`runtime::ThreadState`); null outside the
    /// runtime.
    pub thread: *mut std::ffi::c_void,
}

impl Cpu {
    pub fn new(mem_base: *mut u8) -> Self {
        Cpu {
            regs: [0; 8],
            eflags: 0,
            fs_base: 0,
            mem_base,
            fpu: [0.0; 8],
            fpu_top: 0,
            fpu_control: 0x027f,
            fpu_status: 0,
            fpu_tags: 0,
            mxcsr: 0x1f80,
            mm: [0; 8],
            xmm: [[0; 16]; 8],
            process: std::ptr::null(),
            ret_addr: 0,
            ret_slot: 0,
            resume_eip: 0,
            thread: std::ptr::null_mut(),
        }
    }
}

/// Host entry point of a recompiled guest function or a host import.
pub type GuestFn = unsafe extern "C" fn(cpu: *mut Cpu);
