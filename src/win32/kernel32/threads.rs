//! Thread creation and control, and thread-local storage.
//!
//! `CreateThread` builds the new thread's stack, TEB and CPU and hands it
//! to the process thread starter (installed by the code runner). Until a
//! starter exists, runnable threads stay parked and can be collected with
//! `Process::take_pending_threads`. A running thread that gets suspended
//! stops at its next host call (`Process::stop_if_suspended`).

use super::{ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_NOT_ENOUGH_MEMORY, ERROR_NO_MORE_ITEMS, put_u32};
use crate::mem::Fault;
use crate::win32::abi::{Ctx, stdcall};
use crate::win32::handles::{CURRENT_THREAD, Object, WaitKind};
use crate::win32::table::HostTable;
use crate::win32::thread::{TLS_OUT_OF_INDEXES, ThreadState, tls_slot_addr};

const CREATE_SUSPENDED: u32 = 0x4;
const STILL_ACTIVE: u32 = 259;
const THREAD_PRIORITY_ERROR_RETURN: u32 = 0x7FFF_FFFF;

pub fn register(t: &mut HostTable) {
    let k = "kernel32";
    t.add(k, "TlsAlloc", stdcall!(tls_alloc));
    t.add(k, "TlsFree", stdcall!(tls_free));
    t.add(k, "TlsGetValue", stdcall!(tls_get_value));
    t.add(k, "TlsSetValue", stdcall!(tls_set_value));
    t.add(k, "CreateThread", stdcall!(create_thread));
    t.add(k, "ResumeThread", stdcall!(resume_thread));
    t.add(k, "SuspendThread", stdcall!(suspend_thread));
    t.add(k, "GetCurrentThread", stdcall!(get_current_thread));
    t.add(k, "GetCurrentThreadId", stdcall!(get_current_thread_id));
    t.add(k, "SetThreadPriority", stdcall!(set_thread_priority));
    t.add(k, "GetThreadPriority", stdcall!(get_thread_priority));
    t.add(k, "GetExitCodeThread", stdcall!(get_exit_code_thread));
}

/// Writes `value` into TLS slot `index` of every thread.
fn set_slot_everywhere(ctx: &Ctx, index: u32, value: u32) {
    let threads = ctx.process.threads.lock().unwrap();
    for record in threads.records.values() {
        if let Some(addr) = tls_slot_addr(ctx.mem(), record.teb, index) {
            let _ = ctx.mem().write_u32(addr, value);
        }
    }
}

fn tls_alloc(ctx: &mut Ctx) -> u32 {
    let index = ctx.process.tls.lock().unwrap().alloc();
    match index {
        Some(index) => {
            set_slot_everywhere(ctx, index, 0);
            index
        }
        None => ctx.fail(ERROR_NO_MORE_ITEMS, TLS_OUT_OF_INDEXES),
    }
}

fn tls_free(ctx: &mut Ctx, index: u32) -> bool {
    if !ctx.process.tls.lock().unwrap().free(index) {
        return ctx.fail(ERROR_INVALID_PARAMETER, false);
    }
    set_slot_everywhere(ctx, index, 0);
    true
}

fn tls_get_value(ctx: &mut Ctx, index: u32) -> Result<u32, Fault> {
    if !ctx.process.tls.lock().unwrap().is_allocated(index) {
        return Ok(ctx.fail(ERROR_INVALID_PARAMETER, 0));
    }
    let addr = tls_slot_addr(ctx.mem(), ctx.teb(), index).expect("allocated slot has an address");
    let value = ctx.mem().read_u32(addr)?;
    // A successful call clears the last error, which callers rely on to
    // tell a stored 0 from a failure.
    ctx.set_last_error(0);
    Ok(value)
}

fn tls_set_value(ctx: &mut Ctx, index: u32, value: u32) -> Result<bool, Fault> {
    if !ctx.process.tls.lock().unwrap().is_allocated(index) {
        return Ok(ctx.fail(ERROR_INVALID_PARAMETER, false));
    }
    let addr = tls_slot_addr(ctx.mem(), ctx.teb(), index).expect("allocated slot has an address");
    ctx.mem().write_u32(addr, value)?;
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn create_thread(
    ctx: &mut Ctx,
    _security: u32,
    stack_size: u32,
    start: u32,
    parameter: u32,
    flags: u32,
    thread_id: u32,
) -> Result<u32, Fault> {
    if start == 0 {
        return Ok(ctx.fail(ERROR_INVALID_PARAMETER, 0));
    }
    let suspended = flags & CREATE_SUSPENDED != 0;
    let (id, cpu) = match ctx.process.new_thread(start, parameter, stack_size, suspended) {
        Ok(created) => created,
        Err(_) => return Ok(ctx.fail(ERROR_NOT_ENOUGH_MEMORY, 0)),
    };
    // Every allocated TLS slot starts out zero in the new thread (the TEB
    // is fresh memory), as on Windows.
    let object = ctx.process.threads.lock().unwrap().objects.get(&id).cloned().expect("thread object");
    let handle = ctx.process.handles.lock().unwrap().insert(Object::Waitable(object));
    put_u32(ctx.mem(), thread_id, id)?;
    if suspended {
        ctx.process.threads.lock().unwrap().parked.insert(id, crate::win32::thread::ParkedCpu(cpu));
    } else {
        ctx.process.start_thread(id, cpu);
    }
    Ok(handle)
}

/// Thread id behind a thread handle (or the current-thread pseudo-handle).
fn thread_id_of(ctx: &Ctx, handle: u32) -> Option<u32> {
    if handle == CURRENT_THREAD {
        return Some(ctx.thread_id());
    }
    match ctx.process.handles.lock().unwrap().get(handle) {
        Some(Object::Waitable(object)) => match object.kind {
            WaitKind::Thread(id) => Some(id),
            _ => None,
        },
        _ => None,
    }
}

fn resume_thread(ctx: &mut Ctx, handle: u32) -> u32 {
    let Some(id) = thread_id_of(ctx, handle) else { return ctx.fail(ERROR_INVALID_HANDLE, u32::MAX) };
    let mut threads = ctx.process.threads.lock().unwrap();
    let Some(record) = threads.records.get_mut(&id) else {
        drop(threads);
        return ctx.fail(ERROR_INVALID_HANDLE, u32::MAX);
    };
    let previous = record.suspend_count;
    if previous == 0 {
        return 0;
    }
    if record.state == ThreadState::Running {
        return ctx.process.resume_running(record);
    }
    record.suspend_count -= 1;
    if record.suspend_count == 0 && record.state == ThreadState::Suspended {
        record.state = ThreadState::Pending;
        let parked = threads.parked.remove(&id);
        drop(threads);
        if let Some(parked) = parked {
            ctx.process.start_thread(id, parked.0);
        }
    }
    previous
}

fn suspend_thread(ctx: &mut Ctx, handle: u32) -> u32 {
    let Some(id) = thread_id_of(ctx, handle) else { return ctx.fail(ERROR_INVALID_HANDLE, u32::MAX) };
    let mut threads = ctx.process.threads.lock().unwrap();
    match threads.records.get_mut(&id) {
        Some(record) if matches!(record.state, ThreadState::Suspended | ThreadState::Pending) => {
            let previous = record.suspend_count;
            record.suspend_count += 1;
            record.state = ThreadState::Suspended;
            previous
        }
        Some(record) if record.state == ThreadState::Running => ctx.process.suspend_running(record),
        Some(_) => {
            drop(threads);
            ctx.fail(ERROR_INVALID_HANDLE, u32::MAX)
        }
        None => {
            drop(threads);
            ctx.fail(ERROR_INVALID_HANDLE, u32::MAX)
        }
    }
}

fn get_current_thread(_ctx: &mut Ctx) -> u32 {
    CURRENT_THREAD
}

fn get_current_thread_id(ctx: &mut Ctx) -> u32 {
    ctx.thread_id()
}

fn set_thread_priority(ctx: &mut Ctx, handle: u32, priority: i32) -> bool {
    let Some(id) = thread_id_of(ctx, handle) else { return ctx.fail(ERROR_INVALID_HANDLE, false) };
    match ctx.process.threads.lock().unwrap().records.get_mut(&id) {
        Some(record) => {
            record.priority = priority;
            true
        }
        None => false,
    }
}

fn get_thread_priority(ctx: &mut Ctx, handle: u32) -> u32 {
    let Some(id) = thread_id_of(ctx, handle) else { return ctx.fail(ERROR_INVALID_HANDLE, THREAD_PRIORITY_ERROR_RETURN) };
    let priority = ctx.process.threads.lock().unwrap().records.get(&id).map(|r| r.priority as u32);
    priority.unwrap_or_else(|| ctx.fail(ERROR_INVALID_HANDLE, THREAD_PRIORITY_ERROR_RETURN))
}

fn get_exit_code_thread(ctx: &mut Ctx, handle: u32, code: u32) -> Result<bool, Fault> {
    let Some(id) = thread_id_of(ctx, handle) else { return Ok(ctx.fail(ERROR_INVALID_HANDLE, false)) };
    let state = ctx.process.threads.lock().unwrap().records.get(&id).map(|r| r.state);
    let value = match state {
        Some(ThreadState::Exited(exit)) => exit,
        Some(_) => STILL_ACTIVE,
        None => return Ok(ctx.fail(ERROR_INVALID_HANDLE, false)),
    };
    ctx.mem().write_u32(code, value)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::cpu::ESP;
    use crate::win32::testing::TestEnv;

    #[test]
    fn tls_slots() {
        let mut env = TestEnv::new();
        let a = env.call("kernel32", "TlsAlloc", &[]);
        let b = env.call("kernel32", "TlsAlloc", &[]);
        assert_eq!((a, b), (0, 1));
        env.set_last_error(77);
        assert_eq!(env.call("kernel32", "TlsGetValue", &[a]), 0);
        assert_eq!(env.last_error(), 0);
        assert_eq!(env.call("kernel32", "TlsSetValue", &[b, 0x1234]), 1);
        assert_eq!(env.call("kernel32", "TlsGetValue", &[b]), 0x1234);
        assert_eq!(env.u32_at(env.cpu.fs_base + 0xE10 + 4), 0x1234, "slot lives in the TEB");
        assert_eq!(env.call("kernel32", "TlsFree", &[b]), 1);
        assert_eq!(env.call("kernel32", "TlsGetValue", &[b]), 0);
        assert_eq!(env.last_error(), ERROR_INVALID_PARAMETER);
        assert_eq!(env.call("kernel32", "TlsAlloc", &[]), 1);
        assert_eq!(env.call("kernel32", "TlsGetValue", &[1]), 0, "reallocated slot is cleared");
        assert_eq!(env.call("kernel32", "TlsSetValue", &[500, 1]), 0);
        // Expansion slots beyond the first 64.
        for _ in 2..70 {
            env.call("kernel32", "TlsAlloc", &[]);
        }
        assert_eq!(env.call("kernel32", "TlsSetValue", &[69, 0xabc]), 1);
        assert_eq!(env.call("kernel32", "TlsGetValue", &[69]), 0xabc);
    }

    #[test]
    fn create_thread_parks_without_starter_and_resumes() {
        let mut env = TestEnv::new();
        let tid_out = env.alloc(4);
        let h = env.call("kernel32", "CreateThread", &[0, 0, 0x0040_1000, 0x55, CREATE_SUSPENDED, tid_out]);
        assert_ne!(h, 0);
        let tid = env.u32_at(tid_out);
        assert_ne!(tid, env.call("kernel32", "GetCurrentThreadId", &[]));
        let code = env.alloc(4);
        assert_eq!(env.call("kernel32", "GetExitCodeThread", &[h, code]), 1);
        assert_eq!(env.u32_at(code), STILL_ACTIVE);
        assert_eq!(env.call("kernel32", "SuspendThread", &[h]), 1);
        assert_eq!(env.call("kernel32", "ResumeThread", &[h]), 2);
        assert!(env.process.take_pending_threads().is_empty(), "still suspended once");
        assert_eq!(env.call("kernel32", "ResumeThread", &[h]), 1);
        let pending = env.process.take_pending_threads();
        assert_eq!(pending.len(), 1);
        let (id, cpu, entry) = &pending[0];
        assert_eq!((*id, *entry), (tid, 0x0040_1000));
        let esp = cpu.regs[ESP];
        assert_eq!(env.u32_at(esp), 0, "return sentinel");
        assert_eq!(env.u32_at(esp + 4), 0x55, "thread parameter");
        assert_eq!(crate::win32::thread::teb_thread_id(env.mem(), cpu.fs_base), tid);
        assert_eq!(env.call("kernel32", "WaitForSingleObject", &[h, 0]), 0x102);
        env.process.thread_exited(tid, 7);
        assert_eq!(env.call("kernel32", "WaitForSingleObject", &[h, 0]), 0);
        assert_eq!(env.call("kernel32", "GetExitCodeThread", &[h, code]), 1);
        assert_eq!(env.u32_at(code), 7);
    }

    #[test]
    fn create_thread_uses_starter() {
        let mut env = TestEnv::new();
        let started: Arc<Mutex<Vec<(u32, u32)>>> = Arc::default();
        let seen = started.clone();
        env.process.set_thread_starter(Box::new(move |process, cpu, entry| {
            let tid = crate::win32::thread::teb_thread_id(&process.mem, cpu.fs_base);
            seen.lock().unwrap().push((tid, entry));
        }));
        let tid_out = env.alloc(4);
        let h = env.call("kernel32", "CreateThread", &[0, 0x2_0000, 0x0040_2000, 0, 0, tid_out]);
        assert_ne!(h, 0);
        assert_eq!(*started.lock().unwrap(), vec![(env.u32_at(tid_out), 0x0040_2000)]);
        assert_eq!(env.call("kernel32", "SetThreadPriority", &[h, 2]), 1);
        assert_eq!(env.call("kernel32", "GetThreadPriority", &[h]), 2);
        assert_eq!(env.call("kernel32", "GetCurrentThread", &[]), CURRENT_THREAD);
        assert_eq!(env.call("kernel32", "GetThreadPriority", &[CURRENT_THREAD]), 0);
    }

    /// A loading-screen thread is stopped with `SuspendThread` while it
    /// runs; it must not run guest code again until resumed.
    #[test]
    fn suspended_running_thread_stops_at_its_next_host_call() {
        let mut env = TestEnv::new();
        let tebs: Arc<Mutex<Vec<u32>>> = Arc::default();
        let seen = tebs.clone();
        env.process.set_thread_starter(Box::new(move |_process, cpu, _entry| seen.lock().unwrap().push(cpu.fs_base)));
        let h = env.call("kernel32", "CreateThread", &[0, 0, 0x0040_2000, 0, 0, 0]);
        let teb = tebs.lock().unwrap()[0];
        assert_eq!(env.call("kernel32", "SuspendThread", &[h]), 0);
        assert_eq!(env.call("kernel32", "SuspendThread", &[h]), 1);

        let passed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker = {
            let (process, passed) = (env.process.clone(), passed.clone());
            std::thread::spawn(move || {
                process.stop_if_suspended(teb);
                passed.store(true, std::sync::atomic::Ordering::SeqCst);
            })
        };
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!passed.load(std::sync::atomic::Ordering::SeqCst), "suspended thread went on");
        assert_eq!(env.call("kernel32", "ResumeThread", &[h]), 2);
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!passed.load(std::sync::atomic::Ordering::SeqCst), "still suspended once");
        assert_eq!(env.call("kernel32", "ResumeThread", &[h]), 1);
        worker.join().unwrap();
        assert!(passed.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(env.call("kernel32", "ResumeThread", &[h]), 0);
        // Other threads never stop.
        env.process.stop_if_suspended(env.cpu.fs_base);
    }
}
