//! Guest address space.
//!
//! The whole 32-bit guest address space is one 4 GiB host reservation made
//! with `PROT_NONE`; guest address `a` lives at host address `base + a`.
//! On top of it sits an allocator with the semantics of `VirtualAlloc`,
//! `VirtualFree`, `VirtualProtect` and `VirtualQuery`: regions are reserved
//! at 64 KiB granularity and committed in 4 KiB guest pages.
//!
//! The host page (16 KiB on Apple Silicon) is larger than the guest page, so
//! host protection is tracked per host page: a host page is read-write as
//! soon as one guest page inside it is committed, and `PROT_NONE` otherwise.
//! Guest page protections are kept only in the bookkeeping, where
//! `VirtualQuery` reports them and the checked accessors below enforce them.
//! Recompiled code is never executed from guest memory, so no host page is
//! ever executable. Guest addresses below 64 KiB are never allocated, which
//! keeps the null page faulting.

#![allow(dead_code)]

use std::fmt;
use std::sync::Mutex;

pub const GUEST_PAGE: u32 = 0x1000;
pub const ALLOCATION_GRANULARITY: u32 = 0x1_0000;
/// Lowest address the allocator hands out.
pub const USER_MIN: u32 = 0x1_0000;
/// End (exclusive) of the range searched for allocations without an address.
pub const USER_MAX: u32 = 0x7FFF_0000;

pub const MEM_COMMIT: u32 = 0x1000;
pub const MEM_RESERVE: u32 = 0x2000;
pub const MEM_DECOMMIT: u32 = 0x4000;
pub const MEM_RELEASE: u32 = 0x8000;
pub const MEM_FREE: u32 = 0x1_0000;
pub const MEM_PRIVATE: u32 = 0x2_0000;
pub const MEM_MAPPED: u32 = 0x4_0000;
pub const MEM_RESET: u32 = 0x8_0000;
pub const MEM_TOP_DOWN: u32 = 0x10_0000;
pub const MEM_IMAGE: u32 = 0x100_0000;

pub const PAGE_NOACCESS: u32 = 0x01;
pub const PAGE_READONLY: u32 = 0x02;
pub const PAGE_READWRITE: u32 = 0x04;
pub const PAGE_WRITECOPY: u32 = 0x08;
pub const PAGE_EXECUTE: u32 = 0x10;
pub const PAGE_EXECUTE_READ: u32 = 0x20;
pub const PAGE_EXECUTE_READWRITE: u32 = 0x40;
pub const PAGE_EXECUTE_WRITECOPY: u32 = 0x80;
pub const PAGE_GUARD: u32 = 0x100;
pub const PAGE_NOCACHE: u32 = 0x200;
pub const PAGE_WRITECOMBINE: u32 = 0x400;

pub const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;
pub const ERROR_INVALID_PARAMETER: u32 = 87;
pub const ERROR_INVALID_ADDRESS: u32 = 487;

const GUEST_PAGES: usize = 1 << 20;
const GRANULES: usize = 1 << 16;

/// A guest access that touched memory the guest may not access that way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fault {
    pub addr: u32,
    pub write: bool,
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = if self.write { "write" } else { "read" };
        write!(f, "guest {kind} fault at {:#010x}", self.addr)
    }
}

impl std::error::Error for Fault {}

/// What `VirtualQuery` reports for one region (`MEMORY_BASIC_INFORMATION`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegionInfo {
    pub base: u32,
    pub allocation_base: u32,
    pub allocation_protect: u32,
    pub size: u32,
    pub state: u32,
    pub protect: u32,
    pub kind: u32,
}

/// Bookkeeping of one guest page, packed in a `u64` so that the 1 Mi-entry
/// table starts as lazily zeroed host memory.
///
/// Bits 0..20 hold the allocation base page number, 20..36 the page
/// protection, 36..52 the protection given at reservation, 52..54 the state
/// (0 free, 1 reserved, 2 committed) and 54..56 the region type
/// (1 private, 2 image, 3 mapped).
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Page(u64);

const STATE_FREE: u64 = 0;
const STATE_RESERVED: u64 = 1;
const STATE_COMMITTED: u64 = 2;

impl Page {
    fn new(alloc_base: u32, protect: u32, alloc_protect: u32, state: u64, kind: u32) -> Self {
        let kind = match kind {
            MEM_IMAGE => 2,
            MEM_MAPPED => 3,
            _ => 1,
        };
        Page(
            u64::from(alloc_base >> 12)
                | u64::from(protect & 0xffff) << 20
                | u64::from(alloc_protect & 0xffff) << 36
                | state << 52
                | kind << 54,
        )
    }
    fn alloc_base(self) -> u32 {
        ((self.0 & 0xf_ffff) as u32) << 12
    }
    fn protect(self) -> u32 {
        ((self.0 >> 20) & 0xffff) as u32
    }
    fn alloc_protect(self) -> u32 {
        ((self.0 >> 36) & 0xffff) as u32
    }
    fn state(self) -> u64 {
        (self.0 >> 52) & 3
    }
    fn kind(self) -> u32 {
        match (self.0 >> 54) & 3 {
            2 => MEM_IMAGE,
            3 => MEM_MAPPED,
            _ => MEM_PRIVATE,
        }
    }
    fn with_state(self, state: u64, protect: u32) -> Self {
        let cleared = self.0 & !(0xffff << 20) & !(3 << 52);
        Page(cleared | u64::from(protect & 0xffff) << 20 | state << 52)
    }
}

struct Table {
    pages: Vec<Page>,
    /// Whether each 64 KiB granule is touched by a reservation.
    granules: Vec<bool>,
    /// Number of committed guest pages inside each host page.
    host_committed: Vec<u16>,
    next_search: u32,
}

/// The guest's 4 GiB address space.
pub struct GuestMemory {
    base: *mut u8,
    host_page: u32,
    table: Mutex<Table>,
}

// The mapping is shared by every guest thread; the table is behind a mutex
// and raw guest memory accesses have the same race semantics as on Windows.
unsafe impl Send for GuestMemory {}
unsafe impl Sync for GuestMemory {}

const SPACE: usize = 1 << 32;

impl GuestMemory {
    pub fn new() -> std::io::Result<Self> {
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                SPACE,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        let host_page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u32;
        assert!(host_page.is_power_of_two() && host_page <= ALLOCATION_GRANULARITY);
        Ok(GuestMemory {
            base: base.cast(),
            host_page,
            table: Mutex::new(Table {
                pages: vec![Page::default(); GUEST_PAGES],
                granules: vec![false; GRANULES],
                host_committed: vec![0; SPACE / host_page as usize],
                next_search: USER_MIN,
            }),
        })
    }

    /// Host address of guest address 0 (`Cpu::mem_base`).
    pub fn base(&self) -> *mut u8 {
        self.base
    }

    pub fn host_page_size(&self) -> u32 {
        self.host_page
    }

    /// Host pointer for a guest address, without any check.
    pub fn host_ptr(&self, addr: u32) -> *mut u8 {
        unsafe { self.base.add(addr as usize) }
    }

    // ---------------------------------------------------------------- allocator

    /// `VirtualAlloc`: returns the region (or page) base, or a Win32 error.
    pub fn alloc(&self, addr: u32, size: u32, alloc_type: u32, protect: u32) -> Result<u32, u32> {
        self.alloc_kind(addr, size, alloc_type, protect, MEM_PRIVATE)
    }

    /// `VirtualAlloc` that also chooses the region type (`MEM_IMAGE` for
    /// mapped modules, `MEM_MAPPED` for file views).
    pub fn alloc_kind(
        &self,
        addr: u32,
        size: u32,
        alloc_type: u32,
        protect: u32,
        kind: u32,
    ) -> Result<u32, u32> {
        if size == 0 || !valid_protect(protect) {
            return Err(ERROR_INVALID_PARAMETER);
        }
        let mut t = self.table.lock().unwrap();
        if alloc_type & MEM_RESET != 0 {
            return if addr == 0 { Err(ERROR_INVALID_PARAMETER) } else { Ok(addr & !(GUEST_PAGE - 1)) };
        }
        let reserve = alloc_type & MEM_RESERVE != 0 || (addr == 0 && alloc_type & MEM_COMMIT != 0);
        let commit = alloc_type & MEM_COMMIT != 0;
        if !reserve && !commit {
            return Err(ERROR_INVALID_PARAMETER);
        }
        if reserve {
            let base = addr & !(ALLOCATION_GRANULARITY - 1);
            let end = page_round_up(u64::from(addr) + u64::from(size));
            let len = end - u64::from(base);
            if len > u64::from(u32::MAX) {
                return Err(ERROR_NOT_ENOUGH_MEMORY);
            }
            let base = if addr == 0 {
                t.find_free(len as u32, alloc_type & MEM_TOP_DOWN != 0)
                    .ok_or(ERROR_NOT_ENOUGH_MEMORY)?
            } else {
                if base < USER_MIN || !t.range_free(base, len as u32) {
                    return Err(ERROR_INVALID_ADDRESS);
                }
                base
            };
            t.reserve(base, len as u32, protect, kind);
            if commit {
                let first = if addr == 0 { base } else { addr & !(GUEST_PAGE - 1) };
                let end = if addr == 0 { u64::from(base) + len } else { end };
                self.commit_pages(&mut t, first, (end - u64::from(first)) as u32, protect);
            }
            return Ok(base);
        }
        let first = addr & !(GUEST_PAGE - 1);
        let end = page_round_up(u64::from(addr) + u64::from(size));
        let len = (end - u64::from(first)) as u32;
        if end > SPACE as u64 || !t.same_region(first, len) {
            return Err(ERROR_INVALID_ADDRESS);
        }
        self.commit_pages(&mut t, first, len, protect);
        Ok(first)
    }

    /// `VirtualFree` with `MEM_RELEASE` or `MEM_DECOMMIT`.
    pub fn free(&self, addr: u32, size: u32, free_type: u32) -> Result<(), u32> {
        let mut t = self.table.lock().unwrap();
        match free_type {
            MEM_RELEASE => {
                let page = t.pages[page_index(addr)];
                if size != 0 || page.state() == STATE_FREE || page.alloc_base() != addr {
                    return Err(if size != 0 { ERROR_INVALID_PARAMETER } else { ERROR_INVALID_ADDRESS });
                }
                let len = t.region_len(addr);
                for p in (addr..addr + len).step_by(GUEST_PAGE as usize) {
                    if t.pages[page_index(p)].state() == STATE_COMMITTED {
                        self.decommit_page(&mut t, p);
                    }
                    t.pages[page_index(p)] = Page::default();
                }
                t.mark_granules(addr, len, false);
                Ok(())
            }
            MEM_DECOMMIT => {
                let page = t.pages[page_index(addr)];
                if page.state() == STATE_FREE {
                    return Err(ERROR_INVALID_ADDRESS);
                }
                let (first, len) = if size == 0 {
                    if page.alloc_base() != addr {
                        return Err(ERROR_INVALID_ADDRESS);
                    }
                    (addr, t.region_len(addr))
                } else {
                    let first = addr & !(GUEST_PAGE - 1);
                    let end = page_round_up(u64::from(addr) + u64::from(size));
                    (first, (end - u64::from(first)) as u32)
                };
                if !t.same_region(first, len) {
                    return Err(ERROR_INVALID_ADDRESS);
                }
                for p in (first..first + len).step_by(GUEST_PAGE as usize) {
                    if t.pages[page_index(p)].state() == STATE_COMMITTED {
                        self.decommit_page(&mut t, p);
                        let i = page_index(p);
                        t.pages[i] = t.pages[i].with_state(STATE_RESERVED, 0);
                    }
                }
                Ok(())
            }
            _ => Err(ERROR_INVALID_PARAMETER),
        }
    }

    /// `VirtualProtect`: returns the previous protection of the first page.
    pub fn protect(&self, addr: u32, size: u32, protect: u32) -> Result<u32, u32> {
        if !valid_protect(protect) || size == 0 {
            return Err(ERROR_INVALID_PARAMETER);
        }
        let mut t = self.table.lock().unwrap();
        let first = addr & !(GUEST_PAGE - 1);
        let end = page_round_up(u64::from(addr) + u64::from(size));
        let len = (end - u64::from(first)) as u32;
        if !t.same_region(first, len) {
            return Err(ERROR_INVALID_ADDRESS);
        }
        let pages = page_index(first)..page_index(first) + (len / GUEST_PAGE) as usize;
        if t.pages[pages.clone()].iter().any(|p| p.state() != STATE_COMMITTED) {
            return Err(ERROR_INVALID_ADDRESS);
        }
        let old = t.pages[pages.start].protect();
        for i in pages {
            t.pages[i] = t.pages[i].with_state(STATE_COMMITTED, protect);
        }
        Ok(old)
    }

    /// `VirtualQuery` for the region containing `addr`.
    pub fn query(&self, addr: u32) -> RegionInfo {
        let t = self.table.lock().unwrap();
        let first = page_index(addr);
        let page = t.pages[first];
        let mut end = first + 1;
        while end < GUEST_PAGES {
            let next = t.pages[end];
            let same = next.state() == page.state()
                && next.protect() == page.protect()
                && (page.state() == STATE_FREE || next.alloc_base() == page.alloc_base());
            if !same {
                break;
            }
            end += 1;
        }
        let base = (first as u32) << 12;
        let size = ((end - first) as u64 * u64::from(GUEST_PAGE)).min(u64::from(u32::MAX)) as u32;
        if page.state() == STATE_FREE {
            return RegionInfo {
                base,
                allocation_base: 0,
                allocation_protect: 0,
                size,
                state: MEM_FREE,
                protect: PAGE_NOACCESS,
                kind: 0,
            };
        }
        RegionInfo {
            base,
            allocation_base: page.alloc_base(),
            allocation_protect: page.alloc_protect(),
            size,
            state: if page.state() == STATE_COMMITTED { MEM_COMMIT } else { MEM_RESERVE },
            protect: if page.state() == STATE_COMMITTED { page.protect() } else { 0 },
            kind: page.kind(),
        }
    }

    fn commit_pages(&self, t: &mut Table, first: u32, len: u32, protect: u32) {
        for p in (u64::from(first)..u64::from(first) + u64::from(len)).step_by(GUEST_PAGE as usize) {
            let p = p as u32;
            let i = page_index(p);
            if t.pages[i].state() != STATE_COMMITTED {
                let host = (p / self.host_page) as usize;
                if t.host_committed[host] == 0 {
                    let start = p & !(self.host_page - 1);
                    let rc = unsafe {
                        libc::mprotect(
                            self.host_ptr(start).cast(),
                            self.host_page as usize,
                            libc::PROT_READ | libc::PROT_WRITE,
                        )
                    };
                    assert_eq!(rc, 0, "mprotect failed: {}", std::io::Error::last_os_error());
                }
                t.host_committed[host] += 1;
            }
            t.pages[i] = t.pages[i].with_state(STATE_COMMITTED, protect);
        }
    }

    /// Drops one committed guest page. Its bytes read as zero when it is
    /// committed again: either the whole host page goes back to fresh
    /// `PROT_NONE` memory, or the guest page is cleared in place.
    fn decommit_page(&self, t: &mut Table, p: u32) {
        let host = (p / self.host_page) as usize;
        t.host_committed[host] -= 1;
        if t.host_committed[host] == 0 {
            let start = p & !(self.host_page - 1);
            let rc = unsafe {
                libc::mmap(
                    self.host_ptr(start).cast(),
                    self.host_page as usize,
                    libc::PROT_NONE,
                    libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_NORESERVE | libc::MAP_FIXED,
                    -1,
                    0,
                )
            };
            assert_ne!(rc, libc::MAP_FAILED, "mmap failed: {}", std::io::Error::last_os_error());
        } else {
            unsafe { std::ptr::write_bytes(self.host_ptr(p), 0, GUEST_PAGE as usize) };
        }
    }

    // ----------------------------------------------------------------- checks

    /// Checks that `[addr, addr + len)` is committed with an accessible
    /// protection (and a writable one when `write`).
    pub fn check(&self, addr: u32, len: u32, write: bool) -> Result<(), Fault> {
        if len == 0 {
            return Ok(());
        }
        let end = u64::from(addr) + u64::from(len);
        if end > SPACE as u64 {
            return Err(Fault { addr: addr.max(u32::MAX - len + 1), write });
        }
        let t = self.table.lock().unwrap();
        let mut p = u64::from(addr & !(GUEST_PAGE - 1));
        while p < end {
            let page = t.pages[page_index(p as u32)];
            if page.state() != STATE_COMMITTED || !accessible(page.protect(), write) {
                return Err(Fault { addr: (p as u32).max(addr), write });
            }
            p += u64::from(GUEST_PAGE);
        }
        Ok(())
    }

    pub fn is_readable(&self, addr: u32, len: u32) -> bool {
        self.check(addr, len, false).is_ok()
    }

    pub fn is_writable(&self, addr: u32, len: u32) -> bool {
        self.check(addr, len, true).is_ok()
    }

    // -------------------------------------------------------------- accessors

    pub fn read_into(&self, addr: u32, out: &mut [u8]) -> Result<(), Fault> {
        self.check(addr, out.len() as u32, false)?;
        unsafe { std::ptr::copy_nonoverlapping(self.host_ptr(addr), out.as_mut_ptr(), out.len()) };
        Ok(())
    }

    pub fn read_bytes(&self, addr: u32, len: u32) -> Result<Vec<u8>, Fault> {
        let mut out = vec![0; len as usize];
        self.read_into(addr, &mut out)?;
        Ok(out)
    }

    pub fn write_bytes(&self, addr: u32, data: &[u8]) -> Result<(), Fault> {
        self.check(addr, data.len() as u32, true)?;
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), self.host_ptr(addr), data.len()) };
        Ok(())
    }

    /// Writes into committed memory regardless of the page protection, as
    /// the loader does when it maps read-only image sections.
    pub fn poke_bytes(&self, addr: u32, data: &[u8]) -> Result<(), Fault> {
        if data.is_empty() {
            return Ok(());
        }
        let t = self.table.lock().unwrap();
        let end = u64::from(addr) + data.len() as u64;
        let mut p = u64::from(addr & !(GUEST_PAGE - 1));
        while p < end {
            if p >= SPACE as u64 || t.pages[page_index(p as u32)].state() != STATE_COMMITTED {
                return Err(Fault { addr: (p as u32).max(addr), write: true });
            }
            p += u64::from(GUEST_PAGE);
        }
        drop(t);
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), self.host_ptr(addr), data.len()) };
        Ok(())
    }

    pub fn fill(&self, addr: u32, len: u32, byte: u8) -> Result<(), Fault> {
        self.check(addr, len, true)?;
        unsafe { std::ptr::write_bytes(self.host_ptr(addr), byte, len as usize) };
        Ok(())
    }

    /// Runs `f` on a checked, writable view of guest memory.
    pub fn with_slice_mut<R>(&self, addr: u32, len: u32, f: impl FnOnce(&mut [u8]) -> R) -> Result<R, Fault> {
        self.check(addr, len, true)?;
        let slice = unsafe { std::slice::from_raw_parts_mut(self.host_ptr(addr), len as usize) };
        Ok(f(slice))
    }

    pub fn read_u8(&self, addr: u32) -> Result<u8, Fault> {
        let mut b = [0; 1];
        self.read_into(addr, &mut b)?;
        Ok(b[0])
    }

    pub fn read_u16(&self, addr: u32) -> Result<u16, Fault> {
        let mut b = [0; 2];
        self.read_into(addr, &mut b)?;
        Ok(u16::from_le_bytes(b))
    }

    pub fn read_u32(&self, addr: u32) -> Result<u32, Fault> {
        let mut b = [0; 4];
        self.read_into(addr, &mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    pub fn read_u64(&self, addr: u32) -> Result<u64, Fault> {
        let mut b = [0; 8];
        self.read_into(addr, &mut b)?;
        Ok(u64::from_le_bytes(b))
    }

    pub fn write_u8(&self, addr: u32, value: u8) -> Result<(), Fault> {
        self.write_bytes(addr, &[value])
    }

    pub fn write_u16(&self, addr: u32, value: u16) -> Result<(), Fault> {
        self.write_bytes(addr, &value.to_le_bytes())
    }

    pub fn write_u32(&self, addr: u32, value: u32) -> Result<(), Fault> {
        self.write_bytes(addr, &value.to_le_bytes())
    }

    pub fn write_u64(&self, addr: u32, value: u64) -> Result<(), Fault> {
        self.write_bytes(addr, &value.to_le_bytes())
    }

    /// Reads a NUL-terminated byte string (without the terminator).
    pub fn read_cstr(&self, addr: u32) -> Result<Vec<u8>, Fault> {
        let mut out = Vec::new();
        let mut a = addr;
        loop {
            let chunk_end = (a | (GUEST_PAGE - 1)).wrapping_add(1);
            let len = if chunk_end == 0 { 0u32.wrapping_sub(a) } else { chunk_end - a };
            self.check(a, len, false)?;
            let chunk = unsafe { std::slice::from_raw_parts(self.host_ptr(a), len as usize) };
            if let Some(end) = chunk.iter().position(|&b| b == 0) {
                out.extend_from_slice(&chunk[..end]);
                return Ok(out);
            }
            out.extend_from_slice(chunk);
            a = a.checked_add(len).ok_or(Fault { addr: u32::MAX, write: false })?;
        }
    }

    /// Reads a NUL-terminated UTF-16 string (without the terminator).
    pub fn read_wstr(&self, addr: u32) -> Result<Vec<u16>, Fault> {
        let mut out = Vec::new();
        let mut a = addr;
        loop {
            let unit = self.read_u16(a)?;
            if unit == 0 {
                return Ok(out);
            }
            out.push(unit);
            a = a.checked_add(2).ok_or(Fault { addr: u32::MAX, write: false })?;
        }
    }

    /// Reads at most `max` bytes, stopping at a NUL.
    pub fn read_cstr_max(&self, addr: u32, max: u32) -> Result<Vec<u8>, Fault> {
        let mut out = Vec::new();
        for i in 0..max {
            let b = self.read_u8(addr.wrapping_add(i))?;
            if b == 0 {
                break;
            }
            out.push(b);
        }
        Ok(out)
    }

    /// Writes `s` followed by a NUL byte.
    pub fn write_cstr(&self, addr: u32, s: &[u8]) -> Result<(), Fault> {
        self.check(addr, s.len() as u32 + 1, true)?;
        self.write_bytes(addr, s)?;
        self.write_u8(addr + s.len() as u32, 0)
    }

    /// Writes `s` followed by a NUL unit.
    pub fn write_wstr(&self, addr: u32, s: &[u16]) -> Result<(), Fault> {
        let mut bytes = Vec::with_capacity(s.len() * 2 + 2);
        for unit in s.iter().chain(std::iter::once(&0)) {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        self.write_bytes(addr, &bytes)
    }
}

impl Drop for GuestMemory {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.base.cast(), SPACE) };
    }
}

impl Table {
    fn range_free(&self, base: u32, len: u32) -> bool {
        let end = u64::from(base) + u64::from(len);
        if end > SPACE as u64 {
            return false;
        }
        let first = (base / ALLOCATION_GRANULARITY) as usize;
        let last = ((end - 1) / u64::from(ALLOCATION_GRANULARITY)) as usize;
        (first..=last).all(|g| !self.granules[g])
    }

    fn find_free(&mut self, len: u32, top_down: bool) -> Option<u32> {
        let granules = len.div_ceil(ALLOCATION_GRANULARITY);
        let lo = USER_MIN / ALLOCATION_GRANULARITY;
        let hi = USER_MAX / ALLOCATION_GRANULARITY;
        if granules > hi - lo {
            return None;
        }
        let fits = |t: &Table, g: u32| (g..g + granules).all(|x| !t.granules[x as usize]);
        if top_down {
            let found = (lo..=hi - granules).rev().find(|&g| fits(self, g))?;
            return Some(found * ALLOCATION_GRANULARITY);
        }
        let start = (self.next_search / ALLOCATION_GRANULARITY).clamp(lo, hi - granules);
        let found = (start..=hi - granules)
            .chain(lo..start)
            .find(|&g| fits(self, g))?;
        self.next_search = (found + granules) * ALLOCATION_GRANULARITY;
        Some(found * ALLOCATION_GRANULARITY)
    }

    fn reserve(&mut self, base: u32, len: u32, protect: u32, kind: u32) {
        let reserved = Page::new(base, 0, protect, STATE_RESERVED, kind);
        let first = page_index(base);
        for i in first..first + (len / GUEST_PAGE) as usize {
            self.pages[i] = reserved;
        }
        self.mark_granules(base, len, true);
    }

    /// A reservation blocks every granule it touches, including the unused
    /// tail of its last granule, as on Windows.
    fn mark_granules(&mut self, base: u32, len: u32, used: bool) {
        let end = u64::from(base) + u64::from(len);
        let last = ((end - 1) / u64::from(ALLOCATION_GRANULARITY)) as u32;
        for g in base / ALLOCATION_GRANULARITY..=last {
            self.granules[g as usize] = used;
        }
    }

    /// Length of the reservation starting at `base`.
    fn region_len(&self, base: u32) -> u32 {
        let first = page_index(base);
        let mut end = first;
        while end < GUEST_PAGES
            && self.pages[end].state() != STATE_FREE
            && self.pages[end].alloc_base() == base
        {
            end += 1;
        }
        ((end - first) as u64 * u64::from(GUEST_PAGE)) as u32
    }

    /// True when every page of the range belongs to one reservation.
    fn same_region(&self, first: u32, len: u32) -> bool {
        if len == 0 || u64::from(first) + u64::from(len) > SPACE as u64 {
            return false;
        }
        let start = self.pages[page_index(first)];
        if start.state() == STATE_FREE {
            return false;
        }
        let pages = page_index(first)..page_index(first) + (len / GUEST_PAGE) as usize;
        self.pages[pages]
            .iter()
            .all(|p| p.state() != STATE_FREE && p.alloc_base() == start.alloc_base())
    }
}

fn page_index(addr: u32) -> usize {
    (addr >> 12) as usize
}

fn page_round_up(addr: u64) -> u64 {
    (addr + u64::from(GUEST_PAGE) - 1) & !u64::from(GUEST_PAGE - 1)
}

fn valid_protect(protect: u32) -> bool {
    let base = protect & 0xff;
    base.count_ones() == 1 && protect & !0x7ff == 0
}

fn accessible(protect: u32, write: bool) -> bool {
    if protect & PAGE_GUARD != 0 {
        return false;
    }
    match protect & 0xff {
        PAGE_NOACCESS => false,
        PAGE_READONLY | PAGE_EXECUTE | PAGE_EXECUTE_READ => !write,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_page_is_never_mapped() {
        let mem = GuestMemory::new().unwrap();
        assert!(mem.read_u32(0).is_err());
        assert_eq!(mem.alloc(0x1000, 0x1000, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE), Err(ERROR_INVALID_ADDRESS));
        let a = mem.alloc(0, 0x1000, MEM_COMMIT, PAGE_READWRITE).unwrap();
        assert!(a >= USER_MIN);
    }

    #[test]
    fn reserve_commit_write_read() {
        let mem = GuestMemory::new().unwrap();
        let base = mem.alloc(0, 0x30000, MEM_RESERVE, PAGE_READWRITE).unwrap();
        assert_eq!(base % ALLOCATION_GRANULARITY, 0);
        assert!(mem.write_u32(base, 1).is_err(), "reserved memory must fault");
        let page = mem.alloc(base + 0x2100, 0x10, MEM_COMMIT, PAGE_READWRITE).unwrap();
        assert_eq!(page, base + 0x2000);
        mem.write_u32(base + 0x2ffc, 0xdead_beef).unwrap();
        assert_eq!(mem.read_u32(base + 0x2ffc).unwrap(), 0xdead_beef);
        assert!(mem.read_u32(base + 0x2ffe).is_err(), "access straddling into reserved page");
        assert!(mem.read_u32(base + 0x1ffc).is_err());
        // Direct host access agrees with the accessors.
        assert_eq!(unsafe { *(mem.host_ptr(base + 0x2ffc) as *const u32) }, 0xdead_beef);
    }

    #[test]
    fn explicit_address_and_collision() {
        let mem = GuestMemory::new().unwrap();
        let a = mem.alloc(0x1000_0000, 0x2_1000, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE).unwrap();
        assert_eq!(a, 0x1000_0000);
        // The last granule is partially used and still unavailable.
        assert_eq!(mem.alloc(0x1002_0000, 0x1000, MEM_RESERVE, PAGE_READWRITE), Err(ERROR_INVALID_ADDRESS));
        assert_eq!(mem.alloc(0x1003_0000, 0x1000, MEM_RESERVE, PAGE_READWRITE), Ok(0x1003_0000));
        // A non-aligned reserve address rounds down to the granule.
        assert_eq!(mem.alloc(0x1005_1234, 0x10, MEM_RESERVE, PAGE_READWRITE), Ok(0x1005_0000));
        assert_eq!(mem.query(0x1005_1000).allocation_base, 0x1005_0000);
        assert_eq!(mem.query(0x1005_1000).state, MEM_RESERVE);
        assert_eq!(mem.query(0x1005_2000).state, MEM_FREE);
    }

    #[test]
    fn decommit_and_release_zero_memory() {
        let mem = GuestMemory::new().unwrap();
        let base = mem.alloc(0, 0x10000, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE).unwrap();
        mem.fill(base, 0x10000, 0xaa).unwrap();
        mem.free(base + 0x1000, 0x1000, MEM_DECOMMIT).unwrap();
        assert!(mem.read_u8(base + 0x1000).is_err());
        assert_eq!(mem.read_u8(base).unwrap(), 0xaa);
        mem.alloc(base + 0x1000, 0x1000, MEM_COMMIT, PAGE_READWRITE).unwrap();
        assert_eq!(mem.read_u8(base + 0x1000).unwrap(), 0, "recommitted page is zero");
        assert_eq!(mem.free(base + 0x1000, 0, MEM_RELEASE), Err(ERROR_INVALID_ADDRESS));
        mem.free(base, 0, MEM_RELEASE).unwrap();
        assert!(mem.read_u8(base).is_err());
        assert_eq!(mem.query(base).state, MEM_FREE);
        let again = mem.alloc(base, 0x10000, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE).unwrap();
        assert_eq!(again, base);
        assert_eq!(mem.read_u8(base + 0x8000).unwrap(), 0);
    }

    #[test]
    fn protect_and_query() {
        let mem = GuestMemory::new().unwrap();
        let base = mem.alloc(0, 0x4000, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE).unwrap();
        assert_eq!(mem.protect(base + 0x1000, 0x2000, PAGE_READONLY), Ok(PAGE_READWRITE));
        assert!(mem.write_u8(base + 0x1000, 1).is_err());
        assert!(mem.read_u8(base + 0x1000).is_ok());
        assert!(mem.poke_bytes(base + 0x1000, &[7]).is_ok());
        assert_eq!(mem.read_u8(base + 0x1000).unwrap(), 7);
        let q = mem.query(base);
        assert_eq!((q.base, q.size, q.state, q.protect, q.kind), (base, 0x1000, MEM_COMMIT, PAGE_READWRITE, MEM_PRIVATE));
        let q = mem.query(base + 0x1800);
        assert_eq!((q.base, q.size, q.protect, q.allocation_base), (base + 0x1000, 0x2000, PAGE_READONLY, base));
        // The unused tail of the 64 KiB unit is free but cannot be reserved.
        assert_eq!(mem.query(base + 0x4000).state, MEM_FREE);
        assert_eq!(mem.alloc(base + 0x8000, 0x1000, MEM_RESERVE, PAGE_READWRITE), Err(ERROR_INVALID_ADDRESS));
        assert_eq!(mem.protect(base + 0x4000, 0x1000, PAGE_READWRITE), Err(ERROR_INVALID_ADDRESS));
    }

    #[test]
    fn commit_outside_reservation_fails() {
        let mem = GuestMemory::new().unwrap();
        assert_eq!(mem.alloc(0x2000_0000, 0x1000, MEM_COMMIT, PAGE_READWRITE), Err(ERROR_INVALID_ADDRESS));
        let a = mem.alloc(0x2000_0000, 0x2000, MEM_RESERVE, PAGE_READWRITE).unwrap();
        assert_eq!(mem.alloc(a + 0x1000, 0x2000, MEM_COMMIT, PAGE_READWRITE), Err(ERROR_INVALID_ADDRESS));
    }

    #[test]
    fn top_down_allocates_high() {
        let mem = GuestMemory::new().unwrap();
        let a = mem.alloc(0, 0x1000, MEM_RESERVE | MEM_TOP_DOWN, PAGE_READWRITE).unwrap();
        assert_eq!(a, USER_MAX - ALLOCATION_GRANULARITY);
    }

    #[test]
    fn strings_round_trip() {
        let mem = GuestMemory::new().unwrap();
        let a = mem.alloc(0, 0x2000, MEM_COMMIT, PAGE_READWRITE).unwrap();
        // A string crossing a page boundary.
        mem.write_cstr(a + 0xffc, b"hello world").unwrap();
        assert_eq!(mem.read_cstr(a + 0xffc).unwrap(), b"hello world");
        let w: Vec<u16> = "caf\u{e9}".encode_utf16().collect();
        mem.write_wstr(a + 0x100, &w).unwrap();
        assert_eq!(mem.read_wstr(a + 0x100).unwrap(), w);
        // An unterminated string running into unmapped memory faults.
        mem.fill(a, 0x2000, b'x').unwrap();
        assert_eq!(mem.read_cstr(a).unwrap_err().addr, a + 0x2000);
        assert_eq!(mem.read_cstr_max(a, 4).unwrap(), b"xxxx");
    }

    #[test]
    fn bounds_at_top_of_address_space() {
        let mem = GuestMemory::new().unwrap();
        assert!(mem.read_u32(u32::MAX - 1).is_err());
        assert!(mem.check(u32::MAX, 2, false).is_err());
    }
}
