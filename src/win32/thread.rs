//! Per-thread guest state: TEB and PEB layout, TLS slots, thread records.
//!
//! Only the TEB/PEB fields that 32-bit code reads directly are populated.
//! The TEB holds the SEH chain head (`fs:[0]`), stack bounds, ids, the last
//! error and the TLS slot arrays, at their Windows XP offsets.

use std::collections::BTreeMap;
use std::sync::Arc;

use super::handles::Waitable;
use crate::cpu::Cpu;
use crate::mem::{GuestMemory, MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE};

pub const TEB_EXCEPTION_LIST: u32 = 0x00;
pub const TEB_STACK_BASE: u32 = 0x04;
pub const TEB_STACK_LIMIT: u32 = 0x08;
pub const TEB_SELF: u32 = 0x18;
pub const TEB_PROCESS_ID: u32 = 0x20;
pub const TEB_THREAD_ID: u32 = 0x24;
pub const TEB_TLS_POINTER: u32 = 0x2C;
pub const TEB_PEB: u32 = 0x30;
pub const TEB_LAST_ERROR: u32 = 0x34;
pub const TEB_TLS_SLOTS: u32 = 0xE10;
pub const TEB_TLS_EXPANSION: u32 = 0xF94;
/// The TEB page is followed by the page of TLS expansion slots.
pub const TEB_REGION: u32 = 0x2000;

pub const PEB_BEING_DEBUGGED: u32 = 0x02;
pub const PEB_IMAGE_BASE: u32 = 0x08;
pub const PEB_PROCESS_HEAP: u32 = 0x18;
pub const PEB_NUMBER_OF_PROCESSORS: u32 = 0x64;
pub const PEB_OS_MAJOR: u32 = 0xA4;
pub const PEB_OS_MINOR: u32 = 0xA8;
pub const PEB_OS_BUILD: u32 = 0xAC;
pub const PEB_OS_PLATFORM: u32 = 0xB0;

pub const TLS_MINIMUM_AVAILABLE: u32 = 64;
pub const TLS_EXPANSION_SLOTS: u32 = 1024;
pub const TLS_OUT_OF_INDEXES: u32 = 0xFFFF_FFFF;
/// End of the SEH chain.
pub const SEH_END: u32 = 0xFFFF_FFFF;

pub const PROCESS_ID: u32 = 0x0F00;

/// Reported Windows version: XP SP2, the platform the game shipped for.
pub const OS_MAJOR: u32 = 5;
pub const OS_MINOR: u32 = 1;
pub const OS_BUILD: u32 = 2600;
pub const NUMBER_OF_PROCESSORS: u32 = 1;

pub fn teb_thread_id(mem: &GuestMemory, teb: u32) -> u32 {
    mem.read_u32(teb + TEB_THREAD_ID).unwrap_or(0)
}

pub fn teb_last_error(mem: &GuestMemory, teb: u32) -> u32 {
    mem.read_u32(teb + TEB_LAST_ERROR).unwrap_or(0)
}

pub fn set_teb_last_error(mem: &GuestMemory, teb: u32, code: u32) {
    let _ = mem.write_u32(teb + TEB_LAST_ERROR, code);
}

/// Guest address of TLS slot `index` in the thread whose TEB is `teb`.
pub fn tls_slot_addr(mem: &GuestMemory, teb: u32, index: u32) -> Option<u32> {
    if index < TLS_MINIMUM_AVAILABLE {
        return Some(teb + TEB_TLS_SLOTS + index * 4);
    }
    let expansion = mem.read_u32(teb + TEB_TLS_EXPANSION).ok()?;
    let index = index - TLS_MINIMUM_AVAILABLE;
    (index < TLS_EXPANSION_SLOTS && expansion != 0).then_some(expansion + index * 4)
}

/// Creates the PEB page.
pub fn create_peb(mem: &GuestMemory, process_heap: u32) -> Result<u32, u32> {
    let peb = mem.alloc(0, 0x1000, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE)?;
    let fields = [
        (PEB_PROCESS_HEAP, process_heap),
        (PEB_NUMBER_OF_PROCESSORS, NUMBER_OF_PROCESSORS),
        (PEB_OS_MAJOR, OS_MAJOR),
        (PEB_OS_MINOR, OS_MINOR),
        (PEB_OS_BUILD, OS_BUILD),
        (PEB_OS_PLATFORM, 2),
    ];
    for (offset, value) in fields {
        mem.write_u32(peb + offset, value).map_err(|_| crate::mem::ERROR_INVALID_ADDRESS)?;
    }
    Ok(peb)
}

/// Allocates and fills a TEB; returns its guest address.
pub fn create_teb(
    mem: &GuestMemory,
    peb: u32,
    thread_id: u32,
    stack_base: u32,
    stack_limit: u32,
) -> Result<u32, u32> {
    let teb = mem.alloc(0, TEB_REGION, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE)?;
    let fields = [
        (TEB_EXCEPTION_LIST, SEH_END),
        (TEB_STACK_BASE, stack_base),
        (TEB_STACK_LIMIT, stack_limit),
        (TEB_SELF, teb),
        (TEB_PROCESS_ID, PROCESS_ID),
        (TEB_THREAD_ID, thread_id),
        (TEB_PEB, peb),
        (TEB_TLS_EXPANSION, teb + 0x1000),
    ];
    for (offset, value) in fields {
        mem.write_u32(teb + offset, value).map_err(|_| crate::mem::ERROR_INVALID_ADDRESS)?;
    }
    Ok(teb)
}

/// Process-wide TLS index allocation.
pub struct TlsSlots {
    used: Vec<bool>,
}

impl Default for TlsSlots {
    fn default() -> Self {
        TlsSlots { used: vec![false; (TLS_MINIMUM_AVAILABLE + TLS_EXPANSION_SLOTS) as usize] }
    }
}

impl TlsSlots {
    pub fn alloc(&mut self) -> Option<u32> {
        let index = self.used.iter().position(|used| !used)?;
        self.used[index] = true;
        Some(index as u32)
    }

    pub fn free(&mut self, index: u32) -> bool {
        match self.used.get_mut(index as usize) {
            Some(used) if *used => {
                *used = false;
                true
            }
            _ => false,
        }
    }

    pub fn is_allocated(&self, index: u32) -> bool {
        self.used.get(index as usize).copied().unwrap_or(false)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadState {
    /// Created and runnable, waiting for a thread starter to run it.
    Pending,
    /// Created with `CREATE_SUSPENDED` (or suspended later).
    Suspended,
    Running,
    Exited(u32),
}

/// Bookkeeping for one guest thread.
#[derive(Clone, Debug)]
pub struct ThreadRecord {
    pub id: u32,
    pub teb: u32,
    /// Lowest address of the stack reservation.
    pub stack_alloc: u32,
    /// Top of the stack (exclusive).
    pub stack_base: u32,
    /// Guest entry point (0 for the main thread).
    pub start: u32,
    pub parameter: u32,
    pub suspend_count: u32,
    pub state: ThreadState,
    pub priority: i32,
}

/// The CPU of a thread that has not started running.
pub struct ParkedCpu(pub Box<Cpu>);

// A parked CPU is not running; it only moves to the thread that starts it.
unsafe impl Send for ParkedCpu {}

#[derive(Default)]
pub struct Threads {
    pub records: BTreeMap<u32, ThreadRecord>,
    /// The waitable object behind every handle to each thread.
    pub objects: BTreeMap<u32, Arc<Waitable>>,
    /// CPUs of created threads that are suspended or waiting for a starter.
    pub parked: BTreeMap<u32, ParkedCpu>,
    next_id: u32,
}

impl Threads {
    pub fn next_id(&mut self) -> u32 {
        // Thread ids are multiples of 4, as on Windows.
        self.next_id += 4;
        0x0F00 + self.next_id
    }
}

/// Allocates a guest stack: reserves `reserve` bytes and commits the top
/// `commit` bytes. Returns (allocation base, stack top).
pub fn create_stack(mem: &GuestMemory, reserve: u32, commit: u32) -> Result<(u32, u32), u32> {
    let reserve = reserve.max(0x1_0000).next_multiple_of(0x1_0000);
    let base = mem.alloc(0, reserve, MEM_RESERVE, PAGE_READWRITE)?;
    // Guest stacks are fully committed: guard-page growth would need fault
    // handling in recompiled code, and a megabyte of lazily backed host
    // memory costs nothing until touched.
    let _ = commit;
    mem.alloc(base, reserve, MEM_COMMIT, PAGE_READWRITE)?;
    Ok((base, base + reserve))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tls_slots_allocate_in_order_and_reuse() {
        let mut tls = TlsSlots::default();
        assert_eq!(tls.alloc(), Some(0));
        assert_eq!(tls.alloc(), Some(1));
        assert!(tls.free(0));
        assert!(!tls.free(0));
        assert_eq!(tls.alloc(), Some(0));
        for _ in 2..TLS_MINIMUM_AVAILABLE + TLS_EXPANSION_SLOTS {
            assert!(tls.alloc().is_some());
        }
        assert_eq!(tls.alloc(), None);
    }

    #[test]
    fn teb_layout() {
        let mem = GuestMemory::new().unwrap();
        let peb = create_peb(&mem, 0x1234_0000).unwrap();
        let teb = create_teb(&mem, peb, 0xf04, 0x0030_0000, 0x0020_0000).unwrap();
        assert_eq!(mem.read_u32(teb).unwrap(), SEH_END);
        assert_eq!(mem.read_u32(teb + TEB_SELF).unwrap(), teb);
        assert_eq!(mem.read_u32(teb + TEB_PEB).unwrap(), peb);
        assert_eq!(teb_thread_id(&mem, teb), 0xf04);
        assert_eq!(mem.read_u32(peb + PEB_PROCESS_HEAP).unwrap(), 0x1234_0000);
        assert_eq!(tls_slot_addr(&mem, teb, 3), Some(teb + 0xE1C));
        assert_eq!(tls_slot_addr(&mem, teb, 64), Some(teb + 0x1000));
        assert_eq!(tls_slot_addr(&mem, teb, 64 + 1024), None);
        set_teb_last_error(&mem, teb, 5);
        assert_eq!(teb_last_error(&mem, teb), 5);
    }
}
