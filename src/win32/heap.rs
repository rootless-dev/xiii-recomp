//! Win32 heaps backed by guest memory.
//!
//! Block metadata lives on the host side (not in headers inside guest
//! memory), so guest buffer overruns cannot corrupt the allocator. Blocks
//! are 8-byte aligned like the Windows heap. Each heap grows by committed
//! segments obtained from the guest allocator; large blocks get their own
//! region. A heap's handle is the address of its first segment, whose first
//! bytes are never handed out.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::mem::{GuestMemory, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE};

pub const HEAP_NO_SERIALIZE: u32 = 0x0000_0001;
pub const HEAP_GENERATE_EXCEPTIONS: u32 = 0x0000_0004;
pub const HEAP_ZERO_MEMORY: u32 = 0x0000_0008;
pub const HEAP_REALLOC_IN_PLACE_ONLY: u32 = 0x0000_0010;

const ALIGN: u32 = 8;
const SEGMENT: u32 = 0x10_0000;
const LARGE_BLOCK: u32 = 0x8_0000;
/// Bytes reserved at the start of the first segment (the heap "header").
const HEADER: u32 = 0x40;

#[derive(Clone, Copy, Debug)]
struct Block {
    size: u32,
    requested: u32,
    large: bool,
}

pub struct Heap {
    pub handle: u32,
    pub flags: u32,
    /// Maximum total size for fixed-size heaps, 0 when growable.
    max_size: u32,
    segments: Vec<(u32, u32)>,
    free_by_addr: BTreeMap<u32, u32>,
    free_by_size: BTreeSet<(u32, u32)>,
    used: HashMap<u32, Block>,
}

impl Heap {
    /// `HeapCreate`.
    pub fn create(mem: &GuestMemory, flags: u32, initial: u32, max_size: u32) -> Option<Heap> {
        let first = if max_size != 0 { initial.max(max_size) } else { initial.max(SEGMENT) };
        let first = first.checked_next_multiple_of(0x1_0000)?;
        let base = mem.alloc(0, first, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE).ok()?;
        let mut heap = Heap {
            handle: base,
            flags,
            max_size,
            segments: vec![(base, first)],
            free_by_addr: BTreeMap::new(),
            free_by_size: BTreeSet::new(),
            used: HashMap::new(),
        };
        heap.insert_free(base + HEADER, first - HEADER);
        Some(heap)
    }

    /// `HeapAlloc`: returns the block address or `None` when out of memory.
    pub fn alloc(&mut self, mem: &GuestMemory, size: u32, flags: u32) -> Option<u32> {
        let block = size.max(1).checked_add(ALIGN - 1)? & !(ALIGN - 1);
        let addr = if block >= LARGE_BLOCK && self.max_size == 0 {
            let region = mem.alloc(0, block, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE).ok()?;
            self.used.insert(region, Block { size: block, requested: size, large: true });
            region
        } else {
            let addr = match self.take_free(block) {
                Some(addr) => addr,
                None => {
                    self.grow(mem, block)?;
                    self.take_free(block)?
                }
            };
            self.used.insert(addr, Block { size: block, requested: size, large: false });
            addr
        };
        if (flags | self.flags) & HEAP_ZERO_MEMORY != 0 {
            mem.fill(addr, size, 0).ok()?;
        }
        Some(addr)
    }

    /// `HeapFree`.
    pub fn free(&mut self, mem: &GuestMemory, addr: u32) -> bool {
        let Some(block) = self.used.remove(&addr) else { return false };
        if block.large {
            return mem.free(addr, 0, MEM_RELEASE).is_ok();
        }
        self.release(addr, block.size);
        true
    }

    /// `HeapSize`.
    pub fn size(&self, addr: u32) -> Option<u32> {
        self.used.get(&addr).map(|b| b.requested)
    }

    pub fn owns(&self, addr: u32) -> bool {
        self.used.contains_key(&addr)
    }

    /// Start and requested size of the block containing `addr`.
    pub fn block_containing(&self, addr: u32) -> Option<(u32, u32)> {
        self.used
            .iter()
            .find(|&(&start, block)| addr >= start && addr - start < block.requested)
            .map(|(&start, block)| (start, block.requested))
    }

    /// `HeapReAlloc`: grows or shrinks in place when possible, otherwise
    /// moves the block (unless `HEAP_REALLOC_IN_PLACE_ONLY`).
    pub fn realloc(&mut self, mem: &GuestMemory, addr: u32, size: u32, flags: u32) -> Option<u32> {
        let block = *self.used.get(&addr)?;
        let needed = size.max(1).checked_add(ALIGN - 1)? & !(ALIGN - 1);
        let result = if self.resize_in_place(addr, block, needed, size) {
            addr
        } else {
            if flags & HEAP_REALLOC_IN_PLACE_ONLY != 0 {
                return None;
            }
            let new = self.alloc(mem, size, flags & !HEAP_ZERO_MEMORY)?;
            let data = mem.read_bytes(addr, block.requested.min(size)).ok()?;
            mem.write_bytes(new, &data).ok()?;
            self.free(mem, addr);
            new
        };
        if (flags | self.flags) & HEAP_ZERO_MEMORY != 0 && size > block.requested {
            mem.fill(result + block.requested, size - block.requested, 0).ok()?;
        }
        Some(result)
    }

    /// Shrinks the block, or grows it into the free range right after it.
    /// Returns false when the block has to move.
    fn resize_in_place(&mut self, addr: u32, block: Block, needed: u32, size: u32) -> bool {
        let available = if needed <= block.size {
            block.size
        } else {
            let next = addr + block.size;
            match self.free_by_addr.get(&next) {
                Some(&next_size) if !block.large && block.size + next_size >= needed => {
                    self.remove_free(next, next_size);
                    block.size + next_size
                }
                _ => return false,
            }
        };
        let kept = if block.large || available - needed < 16 { available } else { needed };
        if kept < available {
            self.release(addr + kept, available - kept);
        }
        self.used.insert(addr, Block { size: kept, requested: size, large: block.large });
        true
    }

    /// Size of the largest free block (`HeapCompact`).
    pub fn largest_free(&self) -> u32 {
        self.free_by_size.iter().next_back().map_or(0, |&(size, _)| size)
    }

    /// Releases every segment and large block (`HeapDestroy`).
    pub fn destroy(self, mem: &GuestMemory) {
        for (&addr, block) in &self.used {
            if block.large {
                let _ = mem.free(addr, 0, MEM_RELEASE);
            }
        }
        for &(base, _) in &self.segments {
            let _ = mem.free(base, 0, MEM_RELEASE);
        }
    }

    fn grow(&mut self, mem: &GuestMemory, block: u32) -> Option<()> {
        if self.max_size != 0 {
            return None;
        }
        let size = block.max(SEGMENT).next_multiple_of(0x1_0000);
        let base = mem.alloc(0, size, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE).ok()?;
        self.segments.push((base, size));
        self.release(base, size);
        Some(())
    }

    fn take_free(&mut self, block: u32) -> Option<u32> {
        let &(size, addr) = self.free_by_size.range((block, 0)..).next()?;
        self.remove_free(addr, size);
        if size > block {
            self.insert_free(addr + block, size - block);
        }
        Some(addr)
    }

    /// Returns a range to the free lists, merging it with its neighbours.
    fn release(&mut self, mut addr: u32, mut size: u32) {
        if let Some((&prev, &prev_size)) = self.free_by_addr.range(..addr).next_back()
            && prev + prev_size == addr
        {
            self.remove_free(prev, prev_size);
            addr = prev;
            size += prev_size;
        }
        if let Some(&next_size) = self.free_by_addr.get(&(addr + size)) {
            self.remove_free(addr + size, next_size);
            size += next_size;
        }
        self.insert_free(addr, size);
    }

    fn insert_free(&mut self, addr: u32, size: u32) {
        self.free_by_addr.insert(addr, size);
        self.free_by_size.insert((size, addr));
    }

    fn remove_free(&mut self, addr: u32, size: u32) {
        self.free_by_addr.remove(&addr);
        self.free_by_size.remove(&(size, addr));
    }
}

/// Every heap of the process.
#[derive(Default)]
pub struct Heaps {
    pub heaps: HashMap<u32, Heap>,
}

impl Heaps {
    pub fn get_mut(&mut self, handle: u32) -> Option<&mut Heap> {
        self.heaps.get_mut(&handle)
    }

    /// The heap that owns block `addr`, if any.
    pub fn owner_of(&mut self, addr: u32) -> Option<&mut Heap> {
        self.heaps.values_mut().find(|h| h.owns(addr))
    }

    /// Start and size of the heap block, of any heap, containing `addr`.
    pub fn block_containing(&self, addr: u32) -> Option<(u32, u32)> {
        self.heaps.values().find_map(|h| h.block_containing(addr))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alloc_free_coalesce() {
        let mem = GuestMemory::new().unwrap();
        let mut heap = Heap::create(&mem, 0, 0, 0).unwrap();
        let a = heap.alloc(&mem, 10, 0).unwrap();
        let b = heap.alloc(&mem, 100, HEAP_ZERO_MEMORY).unwrap();
        let c = heap.alloc(&mem, 1, 0).unwrap();
        assert_ne!(a, heap.handle);
        assert_eq!(a % 8, 0);
        assert!(b >= a + 16 && c >= b + 104);
        assert_eq!(heap.size(b), Some(100));
        assert_eq!(mem.read_bytes(b, 100).unwrap(), vec![0; 100]);
        let largest = heap.largest_free();
        assert!(heap.free(&mem, a));
        assert!(heap.free(&mem, b));
        assert!(!heap.free(&mem, b), "double free is rejected");
        assert!(heap.free(&mem, c));
        assert!(heap.largest_free() > largest, "freed blocks merge back");
        assert_eq!(heap.alloc(&mem, 10, 0), Some(a));
    }

    #[test]
    fn realloc_in_place_and_moving() {
        let mem = GuestMemory::new().unwrap();
        let mut heap = Heap::create(&mem, 0, 0, 0).unwrap();
        let a = heap.alloc(&mem, 16, 0).unwrap();
        mem.write_bytes(a, b"0123456789abcdef").unwrap();
        // The neighbour is free, so growing stays in place.
        assert_eq!(heap.realloc(&mem, a, 64, HEAP_ZERO_MEMORY), Some(a));
        assert_eq!(mem.read_bytes(a + 16, 48).unwrap(), vec![0; 48]);
        let blocker = heap.alloc(&mem, 8, 0).unwrap();
        assert_eq!(blocker, a + 64);
        assert_eq!(heap.realloc(&mem, a, 128, HEAP_REALLOC_IN_PLACE_ONLY), None);
        let moved = heap.realloc(&mem, a, 128, 0).unwrap();
        assert_ne!(moved, a);
        assert_eq!(mem.read_bytes(moved, 16).unwrap(), b"0123456789abcdef");
        assert!(!heap.owns(a));
        assert_eq!(heap.realloc(&mem, moved, 8, 0), Some(moved));
        assert_eq!(heap.size(moved), Some(8));
    }

    #[test]
    fn large_blocks_and_growth() {
        let mem = GuestMemory::new().unwrap();
        let mut heap = Heap::create(&mem, 0, 0, 0).unwrap();
        let big = heap.alloc(&mem, 0x20_0000, 0).unwrap();
        assert_eq!(big % 0x1_0000, 0);
        mem.write_u32(big + 0x1f_fffc, 1).unwrap();
        assert!(heap.free(&mem, big));
        assert!(mem.read_u32(big).is_err());
        let blocks: Vec<u32> = (0..40).map(|_| heap.alloc(&mem, 0x7_0000, 0).unwrap()).collect();
        for &b in &blocks {
            mem.write_u32(b + 0x6_fffc, b).unwrap();
        }
        assert!(heap.segments.len() > 1);
        heap.destroy(&mem);
        assert!(mem.read_u32(blocks[0]).is_err());
    }

    #[test]
    fn fixed_size_heap_runs_out() {
        let mem = GuestMemory::new().unwrap();
        let mut heap = Heap::create(&mem, 0, 0x1000, 0x1_0000).unwrap();
        assert!(heap.alloc(&mem, 0x8000, 0).is_some());
        assert!(heap.alloc(&mem, 0x10_0000, 0).is_none());
        assert!(heap.alloc(&mem, 0x8000, 0).is_none(), "the header leaves less than 0x8000 bytes");
    }
}
