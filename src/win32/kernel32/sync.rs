//! Critical sections, interlocked operations, events, mutexes,
//! semaphores, waits and sleeping.
//!
//! Every waitable state and every critical section changes under the
//! process synchronization lock, and blocked threads wait on its condition
//! variable. A wait that could never end because no other guest thread can
//! run (no thread starter installed) is reported as a deadlock instead of
//! hanging.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use super::{ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_NOT_OWNER, ERROR_TOO_MANY_POSTS, Enc, put_u32};
use crate::mem::{Fault, GuestMemory};
use crate::win32::Process;
use crate::win32::abi::{Ctx, stdcall};
use crate::win32::handles::{CURRENT_THREAD, Object, WaitKind, WaitState, Waitable};
use crate::win32::table::HostTable;
use crate::win32::trap::fatal;

pub const INFINITE: u32 = 0xFFFF_FFFF;
pub const WAIT_OBJECT_0: u32 = 0;
pub const WAIT_TIMEOUT: u32 = 0x102;
pub const WAIT_FAILED: u32 = 0xFFFF_FFFF;
const MAXIMUM_WAIT_OBJECTS: u32 = 64;

const CS_LOCK_COUNT: u32 = 4;
const CS_RECURSION: u32 = 8;
const CS_OWNER: u32 = 12;

pub fn register(t: &mut HostTable) {
    let k = "kernel32";
    t.add(k, "InitializeCriticalSection", stdcall!(initialize_critical_section));
    t.add(k, "InitializeCriticalSectionAndSpinCount", stdcall!(initialize_critical_section_and_spin_count));
    t.add(k, "DeleteCriticalSection", stdcall!(delete_critical_section));
    t.add(k, "EnterCriticalSection", stdcall!(enter_critical_section));
    t.add(k, "TryEnterCriticalSection", stdcall!(try_enter_critical_section));
    t.add(k, "LeaveCriticalSection", stdcall!(leave_critical_section));
    t.add(k, "InterlockedIncrement", stdcall!(interlocked_increment));
    t.add(k, "InterlockedDecrement", stdcall!(interlocked_decrement));
    t.add(k, "InterlockedExchange", stdcall!(interlocked_exchange));
    t.add(k, "InterlockedExchangeAdd", stdcall!(interlocked_exchange_add));
    t.add(k, "InterlockedCompareExchange", stdcall!(interlocked_compare_exchange));
    t.add(k, "CreateEventA", stdcall!(create_event_a));
    t.add(k, "CreateEventW", stdcall!(create_event_w));
    t.add(k, "OpenEventA", stdcall!(open_event_a));
    t.add(k, "SetEvent", stdcall!(set_event));
    t.add(k, "ResetEvent", stdcall!(reset_event));
    t.add(k, "CreateMutexA", stdcall!(create_mutex_a));
    t.add(k, "CreateMutexW", stdcall!(create_mutex_w));
    t.add(k, "OpenMutexA", stdcall!(open_mutex_a));
    t.add(k, "ReleaseMutex", stdcall!(release_mutex));
    t.add(k, "CreateSemaphoreA", stdcall!(create_semaphore_a));
    t.add(k, "CreateSemaphoreW", stdcall!(create_semaphore_w));
    t.add(k, "OpenSemaphoreA", stdcall!(open_semaphore_a));
    t.add(k, "ReleaseSemaphore", stdcall!(release_semaphore));
    t.add(k, "WaitForSingleObject", stdcall!(wait_for_single_object));
    t.add(k, "WaitForSingleObjectEx", stdcall!(wait_for_single_object_ex));
    t.add(k, "WaitForMultipleObjects", stdcall!(wait_for_multiple_objects));
    t.add(k, "Sleep", stdcall!(sleep));
    t.add(k, "SleepEx", stdcall!(sleep_ex));
}

fn initialize_critical_section(ctx: &mut Ctx, cs: u32) -> Result<(), Fault> {
    let mem = ctx.mem();
    mem.fill(cs, 24, 0)?;
    mem.write_u32(cs + CS_LOCK_COUNT, u32::MAX)
}

fn initialize_critical_section_and_spin_count(ctx: &mut Ctx, cs: u32, spin: u32) -> Result<bool, Fault> {
    initialize_critical_section(ctx, cs)?;
    ctx.mem().write_u32(cs + 20, spin)?;
    Ok(true)
}

fn delete_critical_section(ctx: &mut Ctx, cs: u32) -> Result<(), Fault> {
    ctx.mem().fill(cs, 24, 0)
}

fn add_u32(mem: &GuestMemory, addr: u32, delta: i32) -> Result<u32, Fault> {
    let value = mem.read_u32(addr)?.wrapping_add(delta as u32);
    mem.write_u32(addr, value)?;
    Ok(value)
}

/// Takes the critical section if it is free or already ours.
fn try_take(mem: &GuestMemory, cs: u32, tid: u32) -> Result<bool, Fault> {
    let owner = mem.read_u32(cs + CS_OWNER)?;
    if owner == 0 {
        mem.write_u32(cs + CS_OWNER, tid)?;
        mem.write_u32(cs + CS_RECURSION, 1)?;
        Ok(true)
    } else if owner == tid {
        add_u32(mem, cs + CS_RECURSION, 1)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

fn enter_critical_section(ctx: &mut Ctx, cs: u32) -> Result<(), Fault> {
    let tid = ctx.thread_id();
    let mem = ctx.mem();
    let process = ctx.process;
    let mut guard = process.sync.lock().unwrap();
    add_u32(mem, cs + CS_LOCK_COUNT, 1)?;
    while !try_take(mem, cs, tid)? {
        if !process.has_thread_starter() {
            let owner = mem.read_u32(cs + CS_OWNER)?;
            fatal(format_args!("deadlock: thread {tid:#x} waits for critical section {cs:#010x} owned by thread {owner:#x}"));
        }
        guard = process.sync_cv.wait(guard).unwrap();
    }
    Ok(())
}

fn try_enter_critical_section(ctx: &mut Ctx, cs: u32) -> Result<bool, Fault> {
    let tid = ctx.thread_id();
    let _guard = ctx.process.sync.lock().unwrap();
    if try_take(ctx.mem(), cs, tid)? {
        add_u32(ctx.mem(), cs + CS_LOCK_COUNT, 1)?;
        return Ok(true);
    }
    Ok(false)
}

fn leave_critical_section(ctx: &mut Ctx, cs: u32) -> Result<(), Fault> {
    let tid = ctx.thread_id();
    let mem = ctx.mem();
    let _guard = ctx.process.sync.lock().unwrap();
    if mem.read_u32(cs + CS_OWNER)? != tid {
        // Leaving a section one does not own is undefined on Windows; it
        // is ignored here rather than corrupting the owner's state.
        return Ok(());
    }
    add_u32(mem, cs + CS_LOCK_COUNT, -1)?;
    if add_u32(mem, cs + CS_RECURSION, -1)? == 0 {
        mem.write_u32(cs + CS_OWNER, 0)?;
        ctx.process.sync_cv.notify_all();
    }
    Ok(())
}

/// Runs `op` atomically on the guest `u32` at `addr`.
fn atomic(ctx: &mut Ctx, addr: u32, op: impl FnOnce(&AtomicU32) -> u32, fallback: impl FnOnce(u32) -> (u32, u32)) -> Result<u32, Fault> {
    ctx.mem().check(addr, 4, true)?;
    if addr % 4 == 0 {
        let cell = unsafe { &*(ctx.mem().host_ptr(addr) as *const AtomicU32) };
        return Ok(op(cell));
    }
    // Misaligned interlocked operands are serialized by the process lock.
    let _guard = ctx.process.sync.lock().unwrap();
    let old = ctx.mem().read_u32(addr)?;
    let (new, result) = fallback(old);
    ctx.mem().write_u32(addr, new)?;
    Ok(result)
}

fn interlocked_increment(ctx: &mut Ctx, addr: u32) -> Result<u32, Fault> {
    atomic(
        ctx,
        addr,
        |c| c.fetch_add(1, Ordering::SeqCst).wrapping_add(1),
        |old| (old.wrapping_add(1), old.wrapping_add(1)),
    )
}

fn interlocked_decrement(ctx: &mut Ctx, addr: u32) -> Result<u32, Fault> {
    atomic(
        ctx,
        addr,
        |c| c.fetch_sub(1, Ordering::SeqCst).wrapping_sub(1),
        |old| (old.wrapping_sub(1), old.wrapping_sub(1)),
    )
}

fn interlocked_exchange(ctx: &mut Ctx, addr: u32, value: u32) -> Result<u32, Fault> {
    atomic(ctx, addr, |c| c.swap(value, Ordering::SeqCst), |old| (value, old))
}

fn interlocked_exchange_add(ctx: &mut Ctx, addr: u32, value: u32) -> Result<u32, Fault> {
    atomic(ctx, addr, |c| c.fetch_add(value, Ordering::SeqCst), |old| (old.wrapping_add(value), old))
}

fn interlocked_compare_exchange(ctx: &mut Ctx, addr: u32, exchange: u32, comparand: u32) -> Result<u32, Fault> {
    atomic(
        ctx,
        addr,
        |c| match c.compare_exchange(comparand, exchange, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(old) | Err(old) => old,
        },
        |old| (if old == comparand { exchange } else { old }, old),
    )
}

/// Creates (or, for an existing name, opens) a named or anonymous object.
fn create_waitable(ctx: &mut Ctx, name: Option<String>, kind: WaitKind, state: WaitState) -> u32 {
    let mut names = ctx.process.sync.lock().unwrap();
    if let Some(name) = &name
        && let Some(existing) = names.named.get(name).cloned()
    {
        drop(names);
        if std::mem::discriminant(&existing.kind) != std::mem::discriminant(&kind) {
            return ctx.fail(super::ERROR_INVALID_HANDLE, 0);
        }
        let handle = ctx.process.handles.lock().unwrap().insert(Object::Waitable(existing));
        ctx.set_last_error(ERROR_ALREADY_EXISTS);
        return handle;
    }
    let object = Waitable::new(kind, state);
    if let Some(name) = name {
        names.named.insert(name, object.clone());
    }
    drop(names);
    ctx.set_last_error(0);
    ctx.process.handles.lock().unwrap().insert(Object::Waitable(object))
}

fn open_waitable(ctx: &mut Ctx, name: u32, matches: fn(&WaitKind) -> bool) -> Result<u32, Fault> {
    let name = Enc::A.read(ctx.mem(), name)?;
    let found = ctx.process.sync.lock().unwrap().named.get(&name).cloned();
    Ok(match found {
        Some(object) if matches(&object.kind) => ctx.process.handles.lock().unwrap().insert(Object::Waitable(object)),
        _ => ctx.fail(ERROR_FILE_NOT_FOUND, 0),
    })
}

fn waitable(ctx: &Ctx, handle: u32) -> Option<Arc<Waitable>> {
    if handle == CURRENT_THREAD {
        return ctx.process.threads.lock().unwrap().objects.get(&ctx.thread_id()).cloned();
    }
    match ctx.process.handles.lock().unwrap().get(handle) {
        Some(Object::Waitable(object)) => Some(object),
        _ => None,
    }
}

fn create_event(ctx: &mut Ctx, manual: bool, initial: bool, name: u32, enc: Enc) -> Result<u32, Fault> {
    let name = enc.read_opt(ctx.mem(), name)?;
    let state = WaitState { signaled: initial, ..Default::default() };
    Ok(create_waitable(ctx, name, WaitKind::Event { manual_reset: manual }, state))
}

fn create_event_a(ctx: &mut Ctx, _security: u32, manual: bool, initial: bool, name: u32) -> Result<u32, Fault> {
    create_event(ctx, manual, initial, name, Enc::A)
}

fn create_event_w(ctx: &mut Ctx, _security: u32, manual: bool, initial: bool, name: u32) -> Result<u32, Fault> {
    create_event(ctx, manual, initial, name, Enc::W)
}

fn open_event_a(ctx: &mut Ctx, _access: u32, _inherit: u32, name: u32) -> Result<u32, Fault> {
    open_waitable(ctx, name, |k| matches!(k, WaitKind::Event { .. }))
}

fn set_event_state(ctx: &mut Ctx, handle: u32, signaled: bool) -> bool {
    let Some(object) = waitable(ctx, handle).filter(|o| matches!(o.kind, WaitKind::Event { .. })) else {
        return ctx.fail(ERROR_INVALID_HANDLE, false);
    };
    let _guard = ctx.process.sync.lock().unwrap();
    object.state.lock().unwrap().signaled = signaled;
    ctx.process.sync_cv.notify_all();
    true
}

fn set_event(ctx: &mut Ctx, handle: u32) -> bool {
    set_event_state(ctx, handle, true)
}

fn reset_event(ctx: &mut Ctx, handle: u32) -> bool {
    set_event_state(ctx, handle, false)
}

fn create_mutex(ctx: &mut Ctx, owned: bool, name: u32, enc: Enc) -> Result<u32, Fault> {
    let name = enc.read_opt(ctx.mem(), name)?;
    let state = if owned {
        WaitState { owner: ctx.thread_id(), recursion: 1, ..Default::default() }
    } else {
        WaitState::default()
    };
    Ok(create_waitable(ctx, name, WaitKind::Mutex, state))
}

fn create_mutex_a(ctx: &mut Ctx, _security: u32, owned: bool, name: u32) -> Result<u32, Fault> {
    create_mutex(ctx, owned, name, Enc::A)
}

fn create_mutex_w(ctx: &mut Ctx, _security: u32, owned: bool, name: u32) -> Result<u32, Fault> {
    create_mutex(ctx, owned, name, Enc::W)
}

fn open_mutex_a(ctx: &mut Ctx, _access: u32, _inherit: u32, name: u32) -> Result<u32, Fault> {
    open_waitable(ctx, name, |k| matches!(k, WaitKind::Mutex))
}

fn release_mutex(ctx: &mut Ctx, handle: u32) -> bool {
    let Some(object) = waitable(ctx, handle).filter(|o| o.kind == WaitKind::Mutex) else {
        return ctx.fail(ERROR_INVALID_HANDLE, false);
    };
    let tid = ctx.thread_id();
    let _guard = ctx.process.sync.lock().unwrap();
    let mut state = object.state.lock().unwrap();
    if state.owner != tid || state.recursion == 0 {
        drop(state);
        return ctx.fail(ERROR_NOT_OWNER, false);
    }
    state.recursion -= 1;
    if state.recursion == 0 {
        state.owner = 0;
        ctx.process.sync_cv.notify_all();
    }
    true
}

fn create_semaphore(ctx: &mut Ctx, initial: i32, max: i32, name: u32, enc: Enc) -> Result<u32, Fault> {
    if max <= 0 || initial < 0 || initial > max {
        return Ok(ctx.fail(ERROR_INVALID_PARAMETER, 0));
    }
    let name = enc.read_opt(ctx.mem(), name)?;
    let state = WaitState { count: initial, ..Default::default() };
    Ok(create_waitable(ctx, name, WaitKind::Semaphore { max }, state))
}

fn create_semaphore_a(ctx: &mut Ctx, _security: u32, initial: i32, max: i32, name: u32) -> Result<u32, Fault> {
    create_semaphore(ctx, initial, max, name, Enc::A)
}

fn create_semaphore_w(ctx: &mut Ctx, _security: u32, initial: i32, max: i32, name: u32) -> Result<u32, Fault> {
    create_semaphore(ctx, initial, max, name, Enc::W)
}

fn open_semaphore_a(ctx: &mut Ctx, _access: u32, _inherit: u32, name: u32) -> Result<u32, Fault> {
    open_waitable(ctx, name, |k| matches!(k, WaitKind::Semaphore { .. }))
}

fn release_semaphore(ctx: &mut Ctx, handle: u32, count: i32, previous: u32) -> Result<bool, Fault> {
    let Some(object) = waitable(ctx, handle) else { return Ok(ctx.fail(ERROR_INVALID_HANDLE, false)) };
    let WaitKind::Semaphore { max } = object.kind else { return Ok(ctx.fail(ERROR_INVALID_HANDLE, false)) };
    if count <= 0 {
        return Ok(ctx.fail(ERROR_INVALID_PARAMETER, false));
    }
    let guard = ctx.process.sync.lock().unwrap();
    let mut state = object.state.lock().unwrap();
    if state.count + count > max {
        drop(state);
        drop(guard);
        return Ok(ctx.fail(ERROR_TOO_MANY_POSTS, false));
    }
    let old = state.count;
    state.count += count;
    drop(state);
    ctx.process.sync_cv.notify_all();
    drop(guard);
    put_u32(ctx.mem(), previous, old as u32)?;
    Ok(true)
}

/// The common wait loop of `WaitForSingleObject(Ex)` and
/// `WaitForMultipleObjects`.
pub fn wait(process: &Process, tid: u32, objects: &[Arc<Waitable>], all: bool, timeout: u32) -> u32 {
    let deadline = (timeout != INFINITE).then(|| Instant::now() + Duration::from_millis(u64::from(timeout)));
    let mut guard = process.sync.lock().unwrap();
    loop {
        if all {
            if objects.iter().all(|o| o.is_ready(tid)) {
                objects.iter().for_each(|o| o.acquire(tid));
                return WAIT_OBJECT_0;
            }
        } else if let Some(i) = objects.iter().position(|o| o.is_ready(tid)) {
            objects[i].acquire(tid);
            return WAIT_OBJECT_0 + i as u32;
        }
        match deadline {
            Some(deadline) => {
                let now = Instant::now();
                if now >= deadline {
                    return WAIT_TIMEOUT;
                }
                guard = process.sync_cv.wait_timeout(guard, deadline - now).unwrap().0;
            }
            None => {
                if !process.has_thread_starter() {
                    fatal(format_args!(
                        "deadlock: thread {tid:#x} waits forever on {} object(s) no other thread can signal",
                        objects.len()
                    ));
                }
                guard = process.sync_cv.wait(guard).unwrap();
            }
        }
    }
}

fn wait_for_single_object(ctx: &mut Ctx, handle: u32, timeout: u32) -> u32 {
    let Some(object) = waitable(ctx, handle) else { return ctx.fail(ERROR_INVALID_HANDLE, WAIT_FAILED) };
    let tid = ctx.thread_id();
    wait(ctx.process, tid, &[object], false, timeout)
}

fn wait_for_single_object_ex(ctx: &mut Ctx, handle: u32, timeout: u32, _alertable: u32) -> u32 {
    wait_for_single_object(ctx, handle, timeout)
}

fn wait_for_multiple_objects(ctx: &mut Ctx, count: u32, handles: u32, all: bool, timeout: u32) -> Result<u32, Fault> {
    if count == 0 || count > MAXIMUM_WAIT_OBJECTS {
        return Ok(ctx.fail(ERROR_INVALID_PARAMETER, WAIT_FAILED));
    }
    let mut objects = Vec::with_capacity(count as usize);
    for i in 0..count {
        let handle = ctx.mem().read_u32(handles + i * 4)?;
        match waitable(ctx, handle) {
            Some(object) => objects.push(object),
            None => return Ok(ctx.fail(ERROR_INVALID_HANDLE, WAIT_FAILED)),
        }
    }
    let tid = ctx.thread_id();
    Ok(wait(ctx.process, tid, &objects, all, timeout))
}

fn sleep(_ctx: &mut Ctx, ms: u32) {
    if ms == 0 {
        std::thread::yield_now();
    } else if ms != INFINITE {
        std::thread::sleep(Duration::from_millis(u64::from(ms)));
    } else {
        fatal("Sleep(INFINITE) would block the thread forever")
    }
}

fn sleep_ex(ctx: &mut Ctx, ms: u32, _alertable: u32) -> u32 {
    sleep(ctx, ms);
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win32::testing::TestEnv;

    #[test]
    fn critical_sections() {
        let mut env = TestEnv::new();
        let cs = env.alloc(24);
        env.call("kernel32", "InitializeCriticalSection", &[cs]);
        assert_eq!(env.u32_at(cs + CS_LOCK_COUNT), u32::MAX);
        env.call("kernel32", "EnterCriticalSection", &[cs]);
        env.call("kernel32", "EnterCriticalSection", &[cs]);
        let tid = env.call("kernel32", "GetCurrentThreadId", &[]);
        assert_eq!(env.u32_at(cs + CS_OWNER), tid);
        assert_eq!(env.u32_at(cs + CS_RECURSION), 2);
        assert_eq!(env.call("kernel32", "TryEnterCriticalSection", &[cs]), 1);
        for _ in 0..3 {
            env.call("kernel32", "LeaveCriticalSection", &[cs]);
        }
        assert_eq!(env.u32_at(cs + CS_OWNER), 0);
        assert_eq!(env.u32_at(cs + CS_LOCK_COUNT), u32::MAX);
        // Held by another thread: TryEnter fails.
        env.mem().write_u32(cs + CS_OWNER, 0x9999).unwrap();
        assert_eq!(env.call("kernel32", "TryEnterCriticalSection", &[cs]), 0);
        assert_eq!(env.call("kernel32", "InitializeCriticalSectionAndSpinCount", &[cs, 4000]), 1);
        assert_eq!(env.u32_at(cs + 20), 4000);
        env.call("kernel32", "DeleteCriticalSection", &[cs]);
    }

    #[test]
    fn interlocked() {
        let mut env = TestEnv::new();
        let v = env.alloc(8);
        env.mem().write_u32(v, 5).unwrap();
        assert_eq!(env.call("kernel32", "InterlockedIncrement", &[v]), 6);
        assert_eq!(env.call("kernel32", "InterlockedDecrement", &[v]), 5);
        assert_eq!(env.call("kernel32", "InterlockedExchange", &[v, 9]), 5);
        assert_eq!(env.call("kernel32", "InterlockedExchangeAdd", &[v, 3]), 9);
        assert_eq!(env.u32_at(v), 12);
        assert_eq!(env.call("kernel32", "InterlockedCompareExchange", &[v, 1, 11]), 12);
        assert_eq!(env.u32_at(v), 12);
        assert_eq!(env.call("kernel32", "InterlockedCompareExchange", &[v, 1, 12]), 12);
        assert_eq!(env.u32_at(v), 1);
        // Misaligned operand.
        env.mem().write_u32(v + 1, 0).unwrap();
        assert_eq!(env.call("kernel32", "InterlockedDecrement", &[v + 1]), u32::MAX);
        assert_eq!(env.u32_at(v + 1), u32::MAX);
    }

    #[test]
    fn events_mutexes_semaphores() {
        let mut env = TestEnv::new();
        let auto = env.call("kernel32", "CreateEventA", &[0, 0, 1, 0]);
        assert_eq!(env.call("kernel32", "WaitForSingleObject", &[auto, 0]), WAIT_OBJECT_0);
        assert_eq!(env.call("kernel32", "WaitForSingleObject", &[auto, 0]), WAIT_TIMEOUT);
        let start = Instant::now();
        assert_eq!(env.call("kernel32", "WaitForSingleObject", &[auto, 30]), WAIT_TIMEOUT);
        assert!(start.elapsed() >= Duration::from_millis(30));
        assert_eq!(env.call("kernel32", "SetEvent", &[auto]), 1);
        let name = env.cstr("XIIIEvent");
        let manual = env.call("kernel32", "CreateEventA", &[0, 1, 1, name]);
        assert_eq!(env.last_error(), 0);
        let again = env.call("kernel32", "CreateEventA", &[0, 1, 0, name]);
        assert_eq!(env.last_error(), ERROR_ALREADY_EXISTS);
        assert_ne!(again, manual);
        let opened = env.call("kernel32", "OpenEventA", &[0, 0, name]);
        assert_ne!(opened, 0);
        assert_eq!(env.call("kernel32", "WaitForSingleObject", &[manual, 0]), 0);
        assert_eq!(env.call("kernel32", "WaitForSingleObject", &[again, 0]), 0, "manual reset stays signaled");
        assert_eq!(env.call("kernel32", "ResetEvent", &[opened]), 1);
        assert_eq!(env.call("kernel32", "WaitForSingleObject", &[manual, 0]), WAIT_TIMEOUT);

        let handles = env.alloc(8);
        env.mem().write_u32(handles, manual).unwrap();
        env.mem().write_u32(handles + 4, auto).unwrap();
        assert_eq!(env.call("kernel32", "WaitForMultipleObjects", &[2, handles, 0, 0]), 1);
        env.call("kernel32", "SetEvent", &[auto]);
        assert_eq!(env.call("kernel32", "WaitForMultipleObjects", &[2, handles, 1, 0]), WAIT_TIMEOUT);
        env.call("kernel32", "SetEvent", &[manual]);
        assert_eq!(env.call("kernel32", "WaitForMultipleObjects", &[2, handles, 1, 0]), 0);
        assert_eq!(env.call("kernel32", "WaitForSingleObject", &[auto, 0]), WAIT_TIMEOUT, "wait-all consumed it");

        let mutex = env.call("kernel32", "CreateMutexA", &[0, 1, 0]);
        assert_eq!(env.call("kernel32", "WaitForSingleObject", &[mutex, 0]), 0, "owner re-acquires");
        assert_eq!(env.call("kernel32", "ReleaseMutex", &[mutex]), 1);
        assert_eq!(env.call("kernel32", "ReleaseMutex", &[mutex]), 1);
        assert_eq!(env.call("kernel32", "ReleaseMutex", &[mutex]), 0);
        assert_eq!(env.last_error(), ERROR_NOT_OWNER);

        let sem_name = env.cstr("XIIISem");
        let sem = env.call("kernel32", "CreateSemaphoreA", &[0, 1, 2, sem_name]);
        let opened = env.call("kernel32", "OpenSemaphoreA", &[0, 0, sem_name]);
        assert_ne!(opened, 0);
        assert_eq!(env.call("kernel32", "WaitForSingleObject", &[sem, 0]), 0);
        assert_eq!(env.call("kernel32", "WaitForSingleObject", &[opened, 0]), WAIT_TIMEOUT);
        let prev = env.alloc(4);
        assert_eq!(env.call("kernel32", "ReleaseSemaphore", &[sem, 2, prev]), 1);
        assert_eq!(env.u32_at(prev), 0);
        assert_eq!(env.call("kernel32", "ReleaseSemaphore", &[sem, 1, prev]), 0);
        assert_eq!(env.last_error(), ERROR_TOO_MANY_POSTS);
        assert_eq!(env.call("kernel32", "CreateSemaphoreA", &[0, 3, 2, 0]), 0);
        let missing = env.cstr("Nope");
        assert_eq!(env.call("kernel32", "OpenMutexA", &[0, 0, missing]), 0);
        assert_eq!(env.call("kernel32", "WaitForSingleObject", &[0x1234, 0]), WAIT_FAILED);
    }

    #[test]
    fn waits_wake_across_host_threads() {
        let mut env = TestEnv::new();
        // A starter that is never used but tells waits other threads exist.
        env.process.set_thread_starter(Box::new(|_, _, _| {}));
        let event = env.call("kernel32", "CreateEventA", &[0, 0, 0, 0]);
        let object = match env.process.handles.lock().unwrap().get(event) {
            Some(Object::Waitable(o)) => o,
            _ => unreachable!(),
        };
        let process = env.process.clone();
        let setter = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            let _guard = process.sync.lock().unwrap();
            object.state.lock().unwrap().signaled = true;
            process.sync_cv.notify_all();
        });
        assert_eq!(env.call("kernel32", "WaitForSingleObject", &[event, INFINITE]), 0);
        setter.join().unwrap();
    }

    #[test]
    fn sleeping() {
        let mut env = TestEnv::new();
        let start = Instant::now();
        env.call("kernel32", "Sleep", &[15]);
        assert!(start.elapsed() >= Duration::from_millis(15));
        assert_eq!(env.call("kernel32", "SleepEx", &[0, 0]), 0);
    }
}
