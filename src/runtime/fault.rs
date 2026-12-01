//! Host faults in lifted code become guest exceptions.
//!
//! A guest access to unmapped memory faults inside the machine code of a
//! lifted function. The signal handler cannot resume that function: its
//! guest registers live in host registers nobody knows how to map back.
//! Instead it leaves the function's host frame as if it had returned,
//! restoring the registers its prologue saved (from Cranelift's unwind
//! information), records the fault in the thread state and poisons
//! `Cpu::ret_addr`. The caller's return check then finds the pending fault
//! and raises it as a guest `EXCEPTION_ACCESS_VIOLATION`; the guest handler
//! that takes it resumes its own frame through the usual non-local
//! transfer machinery. Faults anywhere else (host code, runtime bugs) are
//! reported and passed on to the previous handler.

use std::cell::Cell;
use std::sync::OnceLock;

use crate::cpu::Cpu;

use super::{NO_RETURN, PendingFault, seh, thread_state};

thread_local! {
    /// The CPU of the guest thread running on this host thread.
    static CURRENT: Cell<*mut Cpu> = const { Cell::new(std::ptr::null_mut()) };
}

/// Marks `cpu` as the guest CPU of the current host thread, for the
/// signal handler. Touching the thread-local here also makes sure it is
/// allocated before a signal handler reads it.
pub fn enter_thread(cpu: *mut Cpu) {
    CURRENT.with(|c| c.set(cpu));
}

pub fn leave_thread() {
    CURRENT.with(|c| c.set(std::ptr::null_mut()));
}

/// Installs the fault handlers once per process.
pub fn install() {
    static INSTALLED: OnceLock<()> = OnceLock::new();
    INSTALLED.get_or_init(|| {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        imp::install();
    });
}

/// A fixed-size text buffer, formatted without allocating (signal context).
struct Buf {
    data: [u8; 768],
    len: usize,
}

impl std::fmt::Write for Buf {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let n = s.len().min(self.data.len() - self.len);
        self.data[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

fn write_stderr(args: std::fmt::Arguments) {
    let mut buf = Buf { data: [0; 768], len: 0 };
    let _ = std::fmt::Write::write_fmt(&mut buf, args);
    // SAFETY: writing a valid buffer to stderr.
    unsafe { libc::write(2, buf.data.as_ptr().cast(), buf.len) };
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod imp {
    use super::*;

    const SIGNALS: [libc::c_int; 4] = [libc::SIGSEGV, libc::SIGBUS, libc::SIGILL, libc::SIGTRAP];

    static PREVIOUS: OnceLock<[libc::sigaction; 4]> = OnceLock::new();

    pub fn install() {
        let mut previous: [libc::sigaction; 4] = unsafe { std::mem::zeroed() };
        for (i, &sig) in SIGNALS.iter().enumerate() {
            // SAFETY: installing a handler with a properly built sigaction.
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = on_signal as *const () as usize;
                action.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
                libc::sigemptyset(&mut action.sa_mask);
                libc::sigaction(sig, &action, &mut previous[i]);
            }
        }
        let _ = PREVIOUS.set(previous);
    }

    /// Hands the signal to whoever handled it before us (the Rust runtime's
    /// stack overflow reporter, or the default action).
    unsafe fn chain(sig: libc::c_int, info: *mut libc::siginfo_t, context: *mut libc::c_void) {
        let index = SIGNALS.iter().position(|&s| s == sig).unwrap_or(0);
        let previous = PREVIOUS.get().map(|p| p[index]);
        match previous {
            Some(action) if action.sa_sigaction != libc::SIG_DFL && action.sa_sigaction != libc::SIG_IGN => {
                if action.sa_flags & libc::SA_SIGINFO != 0 {
                    let f: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) =
                        unsafe { std::mem::transmute(action.sa_sigaction) };
                    f(sig, info, context);
                } else {
                    let f: extern "C" fn(libc::c_int) = unsafe { std::mem::transmute(action.sa_sigaction) };
                    f(sig);
                }
            }
            _ => unsafe {
                // Restore the default action; returning re-runs the faulting
                // instruction, which then terminates the process.
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = libc::SIG_DFL;
                libc::sigaction(sig, &action, std::ptr::null_mut());
            },
        }
    }

    extern "C" fn on_signal(sig: libc::c_int, info: *mut libc::siginfo_t, context: *mut libc::c_void) {
        // SAFETY: the kernel passes valid signal information and context.
        unsafe {
            if !handle(sig, info, context) {
                chain(sig, info, context);
            }
        }
    }

    /// Turns a fault in lifted code into a pending guest exception and
    /// leaves the faulting function. False when the fault is not ours.
    unsafe fn handle(sig: libc::c_int, info: *mut libc::siginfo_t, context: *mut libc::c_void) -> bool {
        let cpu = CURRENT.with(|c| c.get());
        if cpu.is_null() {
            return false;
        }
        // SAFETY: CURRENT holds the live CPU of this thread.
        let cpu = unsafe { &mut *cpu };
        let Some(thread) = (unsafe { thread_state(cpu) }) else { return false };
        let mcontext = unsafe { &mut *(*context.cast::<libc::ucontext_t>()).uc_mcontext };
        let pc = mcontext.__ss.__pc as usize;
        let Some(function) = thread.runtime.code.function_at_host(pc) else {
            write_stderr(format_args!(
                "xiii-recomp: host signal {sig} at pc {pc:#x} outside lifted code (fault address {:#x}) while running guest code\n",
                unsafe { (*info).si_addr as usize }
            ));
            return false;
        };
        let eip = function.meta.guest_address((pc - function.host) as u32).unwrap_or(function.entry);
        let fault = if sig == libc::SIGSEGV || sig == libc::SIGBUS {
            let far = mcontext.__es.__far;
            let base = cpu.mem_base as u64;
            if far < base || far - base >= 1 << 32 {
                write_stderr(format_args!(
                    "xiii-recomp: lifted code at guest {eip:#010x} touched host address {far:#x} outside guest memory\n"
                ));
                return false;
            }
            PendingFault {
                code: seh::STATUS_ACCESS_VIOLATION,
                eip,
                address: (far - base) as u32,
                write: mcontext.__es.__esr & (1 << 6) != 0,
            }
        } else {
            write_stderr(format_args!(
                "xiii-recomp: signal {sig} from a trap in lifted code at guest {eip:#010x} (host pc {pc:#x})\n"
            ));
            return false;
        };
        let ss = &mut mcontext.__ss;
        let frame = &function.meta.frame;
        if frame.has_frame {
            let fp = ss.__fp as usize;
            // SAFETY: inside the body of a function with a frame record,
            // `fp` points at it and the saved registers sit at the offsets
            // its unwind information gives.
            unsafe {
                for saved in &frame.saved {
                    let value = std::ptr::read((fp as isize + saved.fp_offset as isize) as *const u64);
                    if saved.float {
                        mcontext.__ns.__v[saved.reg as usize] = u128::from(value);
                    } else if (saved.reg as usize) < ss.__x.len() {
                        ss.__x[saved.reg as usize] = value;
                    }
                }
                let caller_fp = std::ptr::read(fp as *const u64);
                let return_address = std::ptr::read((fp + 8) as *const u64);
                ss.__sp = fp as u64 + 16;
                ss.__fp = caller_fp;
                ss.__lr = return_address;
                ss.__pc = return_address;
            }
        } else {
            ss.__pc = ss.__lr;
        }
        thread.fault = Some(fault);
        cpu.ret_addr = NO_RETURN;
        true
    }
}
