//! Virtual memory, heaps, `Global*`/`Local*` and pointer probes.
//!
//! `GlobalAlloc`/`LocalAlloc` blocks come from the process heap and are
//! never moved, so a movable handle is the block address itself and
//! `GlobalLock` returns it unchanged.

use super::{ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_NOT_ENOUGH_MEMORY, write_u32s};
use crate::mem::{Fault, MEM_COMMIT};
use crate::win32::abi::{Ctx, stdcall};
use crate::win32::heap::{HEAP_ZERO_MEMORY, Heap};
use crate::win32::table::HostTable;

const GMEM_ZEROINIT: u32 = 0x40;
const GMEM_MODIFY: u32 = 0x80;

pub fn register(t: &mut HostTable) {
    let k = "kernel32";
    t.add(k, "VirtualAlloc", stdcall!(virtual_alloc));
    t.add(k, "VirtualFree", stdcall!(virtual_free));
    t.add(k, "VirtualProtect", stdcall!(virtual_protect));
    t.add(k, "VirtualQuery", stdcall!(virtual_query));
    t.add(k, "HeapCreate", stdcall!(heap_create));
    t.add(k, "HeapDestroy", stdcall!(heap_destroy));
    t.add(k, "HeapAlloc", stdcall!(heap_alloc));
    t.add(k, "HeapFree", stdcall!(heap_free));
    t.add(k, "HeapReAlloc", stdcall!(heap_realloc));
    t.add(k, "HeapSize", stdcall!(heap_size));
    t.add(k, "HeapValidate", stdcall!(heap_validate));
    t.add(k, "HeapCompact", stdcall!(heap_compact));
    t.add(k, "HeapWalk", stdcall!(heap_walk));
    t.add(k, "GetProcessHeap", stdcall!(get_process_heap));
    for (name, f) in [
        ("GlobalAlloc", stdcall!(global_alloc)),
        ("LocalAlloc", stdcall!(global_alloc)),
        ("GlobalFree", stdcall!(global_free)),
        ("LocalFree", stdcall!(global_free)),
        ("GlobalLock", stdcall!(global_lock)),
        ("LocalLock", stdcall!(global_lock)),
        ("GlobalUnlock", stdcall!(global_unlock)),
        ("LocalUnlock", stdcall!(global_unlock)),
        ("GlobalSize", stdcall!(global_size)),
        ("LocalSize", stdcall!(global_size)),
        ("GlobalReAlloc", stdcall!(global_realloc)),
        ("LocalReAlloc", stdcall!(global_realloc)),
        ("GlobalHandle", stdcall!(global_lock)),
        ("LocalHandle", stdcall!(global_lock)),
    ] {
        t.add(k, name, f);
    }
    t.add(k, "GlobalMemoryStatus", stdcall!(global_memory_status));
    t.add(k, "IsBadReadPtr", stdcall!(is_bad_read_ptr));
    t.add(k, "IsBadHugeReadPtr", stdcall!(is_bad_read_ptr));
    t.add(k, "IsBadWritePtr", stdcall!(is_bad_write_ptr));
    t.add(k, "IsBadHugeWritePtr", stdcall!(is_bad_write_ptr));
    t.add(k, "IsBadCodePtr", stdcall!(is_bad_code_ptr));
    t.add(k, "IsBadStringPtrA", stdcall!(is_bad_string_ptr_a));
    t.add(k, "IsBadStringPtrW", stdcall!(is_bad_string_ptr_w));
}

fn virtual_alloc(ctx: &mut Ctx, addr: u32, size: u32, alloc_type: u32, protect: u32) -> u32 {
    match ctx.mem().alloc(addr, size, alloc_type, protect) {
        Ok(base) => base,
        Err(code) => ctx.fail(code, 0),
    }
}

fn virtual_free(ctx: &mut Ctx, addr: u32, size: u32, free_type: u32) -> bool {
    match ctx.mem().free(addr, size, free_type) {
        Ok(()) => true,
        Err(code) => ctx.fail(code, false),
    }
}

fn virtual_protect(ctx: &mut Ctx, addr: u32, size: u32, protect: u32, old: u32) -> Result<bool, Fault> {
    if old == 0 {
        return Ok(ctx.fail(super::ERROR_NOACCESS, false));
    }
    match ctx.mem().protect(addr, size, protect) {
        Ok(previous) => {
            ctx.mem().write_u32(old, previous)?;
            Ok(true)
        }
        Err(code) => Ok(ctx.fail(code, false)),
    }
}

/// Fills a `MEMORY_BASIC_INFORMATION` (28 bytes).
fn virtual_query(ctx: &mut Ctx, addr: u32, info: u32, len: u32) -> Result<u32, Fault> {
    if len < 28 {
        return Ok(ctx.fail(super::ERROR_INSUFFICIENT_BUFFER, 0));
    }
    let r = ctx.mem().query(addr);
    write_u32s(
        ctx.mem(),
        info,
        &[r.base, r.allocation_base, r.allocation_protect, r.size, r.state, r.protect, r.kind],
    )?;
    Ok(28)
}

fn heap_create(ctx: &mut Ctx, flags: u32, initial: u32, max: u32) -> u32 {
    match Heap::create(ctx.mem(), flags, initial, max) {
        Some(heap) => {
            let handle = heap.handle;
            ctx.process.heaps.lock().unwrap().heaps.insert(handle, heap);
            handle
        }
        None => ctx.fail(ERROR_NOT_ENOUGH_MEMORY, 0),
    }
}

fn heap_destroy(ctx: &mut Ctx, handle: u32) -> bool {
    if handle == ctx.process.process_heap {
        return ctx.fail(ERROR_INVALID_PARAMETER, false);
    }
    let heap = ctx.process.heaps.lock().unwrap().heaps.remove(&handle);
    match heap {
        Some(heap) => {
            heap.destroy(ctx.mem());
            true
        }
        None => ctx.fail(ERROR_INVALID_HANDLE, false),
    }
}

fn heap_alloc(ctx: &mut Ctx, handle: u32, flags: u32, size: u32) -> u32 {
    let mut heaps = ctx.process.heaps.lock().unwrap();
    let result = heaps.get_mut(handle).map(|h| h.alloc(ctx.mem(), size, flags));
    drop(heaps);
    match result {
        Some(Some(addr)) => addr,
        Some(None) => ctx.fail(ERROR_NOT_ENOUGH_MEMORY, 0),
        None => ctx.fail(ERROR_INVALID_HANDLE, 0),
    }
}

fn heap_free(ctx: &mut Ctx, handle: u32, _flags: u32, ptr: u32) -> bool {
    if ptr == 0 {
        return true;
    }
    let mut heaps = ctx.process.heaps.lock().unwrap();
    let freed = heaps.get_mut(handle).map(|h| h.free(ctx.mem(), ptr));
    drop(heaps);
    match freed {
        Some(true) => true,
        Some(false) => ctx.fail(ERROR_INVALID_PARAMETER, false),
        None => ctx.fail(ERROR_INVALID_HANDLE, false),
    }
}

fn heap_realloc(ctx: &mut Ctx, handle: u32, flags: u32, ptr: u32, size: u32) -> u32 {
    let mut heaps = ctx.process.heaps.lock().unwrap();
    let result = heaps.get_mut(handle).map(|h| h.realloc(ctx.mem(), ptr, size, flags));
    drop(heaps);
    match result {
        Some(Some(addr)) => addr,
        Some(None) => ctx.fail(ERROR_NOT_ENOUGH_MEMORY, 0),
        None => ctx.fail(ERROR_INVALID_HANDLE, 0),
    }
}

fn heap_size(ctx: &mut Ctx, handle: u32, _flags: u32, ptr: u32) -> u32 {
    let mut heaps = ctx.process.heaps.lock().unwrap();
    let size = heaps.get_mut(handle).and_then(|h| h.size(ptr));
    drop(heaps);
    size.unwrap_or_else(|| ctx.fail(ERROR_INVALID_PARAMETER, u32::MAX))
}

fn heap_validate(ctx: &mut Ctx, handle: u32, _flags: u32, ptr: u32) -> bool {
    let mut heaps = ctx.process.heaps.lock().unwrap();
    match heaps.get_mut(handle) {
        Some(heap) => ptr == 0 || heap.owns(ptr),
        None => false,
    }
}

fn heap_compact(ctx: &mut Ctx, handle: u32, _flags: u32) -> u32 {
    let mut heaps = ctx.process.heaps.lock().unwrap();
    let largest = heaps.get_mut(handle).map(|h| h.largest_free());
    drop(heaps);
    largest.unwrap_or_else(|| ctx.fail(ERROR_INVALID_HANDLE, 0))
}

/// Heap walking is not supported; report an empty walk.
fn heap_walk(ctx: &mut Ctx, _handle: u32, _entry: u32) -> bool {
    ctx.fail(super::ERROR_NO_MORE_ITEMS, false)
}

fn get_process_heap(ctx: &mut Ctx) -> u32 {
    ctx.process.process_heap
}

fn process_heap_op<R>(ctx: &mut Ctx, f: impl FnOnce(&mut Heap, &crate::mem::GuestMemory) -> R) -> R {
    let mut heaps = ctx.process.heaps.lock().unwrap();
    let heap = heaps.get_mut(ctx.process.process_heap).expect("process heap exists");
    f(heap, ctx.mem())
}

fn global_alloc(ctx: &mut Ctx, flags: u32, size: u32) -> u32 {
    let heap_flags = if flags & GMEM_ZEROINIT != 0 { HEAP_ZERO_MEMORY } else { 0 };
    match process_heap_op(ctx, |h, mem| h.alloc(mem, size, heap_flags)) {
        Some(addr) => addr,
        None => ctx.fail(ERROR_NOT_ENOUGH_MEMORY, 0),
    }
}

/// Returns 0 on success and the handle on failure, like `GlobalFree`.
fn global_free(ctx: &mut Ctx, handle: u32) -> u32 {
    if handle == 0 {
        return 0;
    }
    if process_heap_op(ctx, |h, mem| h.free(mem, handle)) { 0 } else { ctx.fail(ERROR_INVALID_HANDLE, handle) }
}

fn global_lock(ctx: &mut Ctx, handle: u32) -> u32 {
    if process_heap_op(ctx, |h, _| h.owns(handle)) { handle } else { ctx.fail(ERROR_INVALID_HANDLE, 0) }
}

fn global_unlock(ctx: &mut Ctx, handle: u32) -> bool {
    // A fixed block has no lock count; Windows reports "not locked".
    let owned = process_heap_op(ctx, |h, _| h.owns(handle));
    ctx.set_last_error(if owned { 0 } else { ERROR_INVALID_HANDLE });
    false
}

fn global_size(ctx: &mut Ctx, handle: u32) -> u32 {
    process_heap_op(ctx, |h, _| h.size(handle)).unwrap_or_else(|| ctx.fail(ERROR_INVALID_HANDLE, 0))
}

fn global_realloc(ctx: &mut Ctx, handle: u32, size: u32, flags: u32) -> u32 {
    if flags & GMEM_MODIFY != 0 {
        return handle;
    }
    let heap_flags = if flags & GMEM_ZEROINIT != 0 { HEAP_ZERO_MEMORY } else { 0 };
    match process_heap_op(ctx, |h, mem| h.realloc(mem, handle, size, heap_flags)) {
        Some(addr) => addr,
        None => ctx.fail(ERROR_NOT_ENOUGH_MEMORY, 0),
    }
}

/// Fills a `MEMORY_STATUS` (32 bytes) describing a 512 MiB machine.
fn global_memory_status(ctx: &mut Ctx, status: u32) -> Result<(), Fault> {
    const PHYSICAL: u32 = 512 << 20;
    const VIRTUAL: u32 = 0x7FFE_0000;
    let mut used = 0u64;
    let mut addr = crate::mem::USER_MIN;
    while addr < crate::mem::USER_MAX {
        let region = ctx.mem().query(addr);
        if region.state == MEM_COMMIT {
            used += u64::from(region.size);
        }
        addr = match region.base.checked_add(region.size) {
            Some(next) if next > addr => next,
            _ => break,
        };
    }
    let used = used.min(u64::from(PHYSICAL)) as u32;
    let load = (u64::from(used) * 100 / u64::from(PHYSICAL)) as u32;
    write_u32s(
        ctx.mem(),
        status,
        &[32, load, PHYSICAL, PHYSICAL - used, 2 * PHYSICAL, 2 * PHYSICAL - used, VIRTUAL, VIRTUAL - used],
    )
}

fn is_bad_read_ptr(ctx: &mut Ctx, ptr: u32, size: u32) -> bool {
    size != 0 && (ptr == 0 || !ctx.mem().is_readable(ptr, size))
}

fn is_bad_write_ptr(ctx: &mut Ctx, ptr: u32, size: u32) -> bool {
    size != 0 && (ptr == 0 || !ctx.mem().is_writable(ptr, size))
}

fn is_bad_code_ptr(ctx: &mut Ctx, ptr: u32) -> bool {
    ptr == 0 || !ctx.mem().is_readable(ptr, 1)
}

fn is_bad_string_ptr_a(ctx: &mut Ctx, ptr: u32, max: u32) -> bool {
    max != 0 && (ptr == 0 || ctx.mem().read_cstr_max(ptr, max).is_err())
}

fn is_bad_string_ptr_w(ctx: &mut Ctx, ptr: u32, max: u32) -> bool {
    if max == 0 {
        return false;
    }
    if ptr == 0 {
        return true;
    }
    for i in 0..max {
        match ctx.mem().read_u16(ptr.wrapping_add(i * 2)) {
            Ok(0) => return false,
            Ok(_) => {}
            Err(_) => return true,
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use crate::mem::*;
    use crate::win32::testing::TestEnv;

    #[test]
    fn virtual_family() {
        let mut env = TestEnv::new();
        let base = env.call("kernel32", "VirtualAlloc", &[0, 0x20000, MEM_RESERVE, PAGE_READWRITE]);
        assert_ne!(base, 0);
        assert_eq!(env.call("kernel32", "VirtualAlloc", &[base + 0x1000, 0x1000, MEM_COMMIT, PAGE_READWRITE]), base + 0x1000);
        let old = env.alloc(4);
        assert_eq!(env.call("kernel32", "VirtualProtect", &[base + 0x1000, 0x1000, PAGE_READONLY, old]), 1);
        assert_eq!(env.u32_at(old), PAGE_READWRITE);
        let mbi = env.alloc(28);
        assert_eq!(env.call("kernel32", "VirtualQuery", &[base + 0x1234, mbi, 28]), 28);
        let fields: Vec<u32> = (0..7).map(|i| env.u32_at(mbi + i * 4)).collect();
        assert_eq!(fields, [base + 0x1000, base, PAGE_READWRITE, 0x1000, MEM_COMMIT, PAGE_READONLY, MEM_PRIVATE]);
        assert_eq!(env.call("kernel32", "IsBadWritePtr", &[base + 0x1000, 4]), 1);
        assert_eq!(env.call("kernel32", "IsBadReadPtr", &[base + 0x1000, 4]), 0);
        assert_eq!(env.call("kernel32", "IsBadReadPtr", &[base + 0x2000, 4]), 1);
        assert_eq!(env.call("kernel32", "IsBadReadPtr", &[0, 0]), 0);
        assert_eq!(env.call("kernel32", "VirtualFree", &[base, 0, MEM_RELEASE]), 1);
        assert_eq!(env.call("kernel32", "VirtualFree", &[base, 0, MEM_RELEASE]), 0);
        assert_eq!(env.last_error(), ERROR_INVALID_ADDRESS);
        assert_eq!(env.call("kernel32", "VirtualAlloc", &[0x1000, 0x1000, MEM_RESERVE, PAGE_READWRITE]), 0);
    }

    #[test]
    fn heap_family() {
        let mut env = TestEnv::new();
        let process_heap = env.call("kernel32", "GetProcessHeap", &[]);
        assert_eq!(process_heap, env.process.process_heap);
        let heap = env.call("kernel32", "HeapCreate", &[0, 0x1000, 0]);
        assert_ne!(heap, 0);
        let p = env.call("kernel32", "HeapAlloc", &[heap, 8 /* HEAP_ZERO_MEMORY */, 100]);
        assert_ne!(p, 0);
        assert_eq!(env.mem().read_bytes(p, 100).unwrap(), vec![0; 100]);
        assert_eq!(env.call("kernel32", "HeapSize", &[heap, 0, p]), 100);
        env.mem().write_bytes(p, b"keep").unwrap();
        let q = env.call("kernel32", "HeapReAlloc", &[heap, 0, p, 0x10000]);
        assert_ne!(q, 0);
        assert_eq!(env.mem().read_bytes(q, 4).unwrap(), b"keep");
        assert_eq!(env.call("kernel32", "HeapSize", &[heap, 0, q]), 0x10000);
        assert_eq!(env.call("kernel32", "HeapValidate", &[heap, 0, q]), 1);
        assert_eq!(env.call("kernel32", "HeapFree", &[heap, 0, q]), 1);
        assert_eq!(env.call("kernel32", "HeapFree", &[heap, 0, q]), 0);
        assert_eq!(env.call("kernel32", "HeapSize", &[heap, 0, q]), u32::MAX);
        assert_eq!(env.call("kernel32", "HeapAlloc", &[0x1234, 0, 4]), 0);
        assert_eq!(env.call("kernel32", "HeapDestroy", &[heap]), 1);
        assert_eq!(env.call("kernel32", "HeapDestroy", &[process_heap]), 0);
    }

    #[test]
    fn global_and_local() {
        let mut env = TestEnv::new();
        let h = env.call("kernel32", "GlobalAlloc", &[0x42 /* GHND */, 64]);
        assert_ne!(h, 0);
        assert_eq!(env.call("kernel32", "GlobalLock", &[h]), h);
        assert_eq!(env.call("kernel32", "GlobalSize", &[h]), 64);
        assert_eq!(env.mem().read_bytes(h, 64).unwrap(), vec![0; 64]);
        assert_eq!(env.call("kernel32", "GlobalUnlock", &[h]), 0);
        assert_eq!(env.last_error(), 0);
        assert_eq!(env.call("kernel32", "GlobalFree", &[h]), 0);
        let l = env.call("kernel32", "LocalAlloc", &[0, 10]);
        let l2 = env.call("kernel32", "LocalReAlloc", &[l, 20, 0x40]);
        assert_eq!(env.call("kernel32", "LocalSize", &[l2]), 20);
        assert_eq!(env.call("kernel32", "LocalFree", &[l2]), 0);
        assert_eq!(env.call("kernel32", "LocalFree", &[l2]), l2);
        let status = env.alloc(32);
        env.call("kernel32", "GlobalMemoryStatus", &[status]);
        assert_eq!(env.u32_at(status), 32);
        assert_eq!(env.u32_at(status + 8), 512 << 20);
    }

    #[test]
    fn string_probes() {
        let mut env = TestEnv::new();
        let s = env.cstr("abc");
        assert_eq!(env.call("kernel32", "IsBadStringPtrA", &[s, 100]), 0);
        assert_eq!(env.call("kernel32", "IsBadStringPtrA", &[0, 100]), 1);
        let w = env.wstr("abc");
        assert_eq!(env.call("kernel32", "IsBadStringPtrW", &[w, 100]), 0);
        assert_eq!(env.call("kernel32", "IsBadCodePtr", &[0]), 1);
    }
}
