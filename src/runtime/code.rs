//! The lifted code of the whole program: guest entry lookup for dispatch,
//! host code ranges for the fault handler and resume points. Code lifted
//! ahead of time sits in a lock-free table; code lifted at run time is
//! added in batches.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock, RwLock};

use crate::cpu::GuestFn;
use crate::lift::{CodeMeta, JitLifter};

/// One lifted guest function.
pub struct FunctionInfo {
    /// Guest entry address.
    pub entry: u32,
    /// Host address and size of its machine code.
    pub host: usize,
    pub size: u32,
    pub meta: CodeMeta,
    /// Blocks it can continue at after a non-local transfer, sorted.
    pub resume: Vec<u32>,
}

/// Open-addressing map from guest entry to host function, read without
/// locks on every dispatch.
struct EntryTable {
    keys: Box<[u32]>,
    fns: Box<[usize]>,
    shift: u32,
    mask: usize,
}

impl EntryTable {
    fn new(entries: &[(u32, usize)]) -> EntryTable {
        let capacity = (entries.len() * 2).next_power_of_two().max(16);
        let mut keys = vec![0u32; capacity].into_boxed_slice();
        let mut fns = vec![0usize; capacity].into_boxed_slice();
        let shift = 32 - capacity.trailing_zeros();
        let mask = capacity - 1;
        for &(key, f) in entries {
            assert_ne!(key, 0, "guest address 0 is not a function");
            let mut i = Self::slot(key, shift);
            while keys[i] != 0 && keys[i] != key {
                i = (i + 1) & mask;
            }
            keys[i] = key;
            fns[i] = f;
        }
        EntryTable { keys, fns, shift, mask }
    }

    #[inline]
    fn slot(key: u32, shift: u32) -> usize {
        (key.wrapping_mul(0x9E37_79B1) >> shift) as usize
    }

    #[inline]
    fn get(&self, key: u32) -> Option<usize> {
        let mut i = Self::slot(key, self.shift);
        loop {
            let k = self.keys[i];
            if k == key {
                return Some(self.fns[i]);
            }
            if k == 0 {
                return None;
            }
            i = (i + 1) & self.mask;
        }
    }
}

/// Most batches of code lifted at run time.
const MAX_BATCHES: usize = 1024;

/// Functions lifted at run time (see `runtime::dynamic`), added in
/// batches. A batch is never removed: retired entries only leave the
/// lookup maps, so references to `FunctionInfo`s stay valid and the fault
/// handler can read the batches without locks.
struct Dynamic {
    /// Set once the first batch was added; lookups skip the maps before.
    present: AtomicBool,
    entries: RwLock<HashMap<u32, (usize, usize)>>,
    batches: Box<[OnceLock<Box<[FunctionInfo]>>]>,
    count: AtomicUsize,
    jits: Mutex<Vec<JitLifter>>,
}

impl Dynamic {
    fn new() -> Dynamic {
        Dynamic {
            present: AtomicBool::new(false),
            entries: RwLock::default(),
            batches: (0..MAX_BATCHES).map(|_| OnceLock::new()).collect(),
            count: AtomicUsize::new(0),
            jits: Mutex::default(),
        }
    }

    fn get(&self, guest: u32) -> Option<&FunctionInfo> {
        if !self.present.load(Ordering::Acquire) {
            return None;
        }
        let (batch, index) = *self.entries.read().unwrap().get(&guest)?;
        self.batches[batch].get().map(|b| &b[index])
    }

    fn at_host(&self, pc: usize) -> Option<&FunctionInfo> {
        let count = self.count.load(Ordering::Acquire).min(MAX_BATCHES);
        self.batches[..count].iter().filter_map(OnceLock::get).find_map(|batch| find_at_host(batch, pc))
    }
}

/// The function of `functions` (sorted by host address) containing `pc`.
fn find_at_host(functions: &[FunctionInfo], pc: usize) -> Option<&FunctionInfo> {
    let i = functions.partition_point(|f| f.host <= pc);
    let f = &functions[i.checked_sub(1)?];
    (pc < f.host + f.size as usize).then_some(f)
}

pub struct Code {
    table: EntryTable,
    /// Sorted by host address.
    functions: Vec<FunctionInfo>,
    by_entry: HashMap<u32, usize>,
    /// The JITs owning the machine code, kept alive with it.
    _jits: Mutex<Vec<JitLifter>>,
    dynamic: Dynamic,
}

impl Code {
    pub fn new(mut functions: Vec<FunctionInfo>, jits: Vec<JitLifter>) -> Code {
        functions.sort_by_key(|f| f.host);
        let entries: Vec<(u32, usize)> = functions.iter().map(|f| (f.entry, f.host)).collect();
        let by_entry = functions.iter().enumerate().map(|(i, f)| (f.entry, i)).collect();
        Code { table: EntryTable::new(&entries), functions, by_entry, _jits: Mutex::new(jits), dynamic: Dynamic::new() }
    }

    /// Host function of the lifted function entered at `guest`.
    #[inline]
    pub fn lookup(&self, guest: u32) -> Option<GuestFn> {
        let host = self.table.get(guest).or_else(|| self.dynamic.get(guest).map(|f| f.host))?;
        // SAFETY: the table only holds addresses of lifted functions, which
        // all have the guest function signature.
        Some(unsafe { std::mem::transmute::<usize, GuestFn>(host) })
    }

    /// Whether `guest` is the entry of a function lifted ahead of time.
    pub fn is_static(&self, guest: u32) -> bool {
        self.table.get(guest).is_some()
    }

    pub fn function(&self, entry: u32) -> Option<&FunctionInfo> {
        match self.by_entry.get(&entry) {
            Some(&i) => Some(&self.functions[i]),
            None => self.dynamic.get(entry),
        }
    }

    /// The lifted function whose machine code contains host address `pc`.
    /// Safe to call from a signal handler: no locks, no allocation.
    pub fn function_at_host(&self, pc: usize) -> Option<&FunctionInfo> {
        find_at_host(&self.functions, pc).or_else(|| self.dynamic.at_host(pc))
    }

    /// Makes functions lifted at run time callable. `jit` owns their
    /// finalized machine code. False (and nothing added) when the batch
    /// limit is reached.
    pub fn add_dynamic(&self, mut functions: Vec<FunctionInfo>, jit: JitLifter) -> bool {
        let d = &self.dynamic;
        let mut entries = d.entries.write().unwrap();
        let batch = d.count.load(Ordering::Acquire);
        if batch >= MAX_BATCHES {
            return false;
        }
        functions.sort_by_key(|f| f.host);
        for (index, f) in functions.iter().enumerate() {
            entries.insert(f.entry, (batch, index));
        }
        let _ = d.batches[batch].set(functions.into_boxed_slice());
        d.count.store(batch + 1, Ordering::Release);
        d.jits.lock().unwrap().push(jit);
        d.present.store(true, Ordering::Release);
        true
    }

    /// Stops dispatching to the run-time functions entered at `entries`
    /// (their guest code was replaced).
    pub fn retire_dynamic(&self, entries: &[u32]) {
        let mut map = self.dynamic.entries.write().unwrap();
        for entry in entries {
            map.remove(entry);
        }
    }

    /// Whether the function entered at `function` can resume at `target`.
    pub fn can_resume(&self, function: u32, target: u32) -> bool {
        self.function(function).is_some_and(|f| f.resume.binary_search(&target).is_ok())
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_table_finds_every_key_and_rejects_others() {
        let entries: Vec<(u32, usize)> = (1..5000u32).map(|i| (0x1000_0000 + i * 7, i as usize * 16)).collect();
        let table = EntryTable::new(&entries);
        for &(k, v) in &entries {
            assert_eq!(table.get(k), Some(v));
        }
        assert_eq!(table.get(0x1000_0001), None);
        assert_eq!(table.get(0x2000_0000), None);
    }
}
