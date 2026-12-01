//! Recursive-descent discovery of function code.
//!
//! Every function is explored as a transaction: its instructions are written
//! into the shared byte map while it is explored and are rolled back if the
//! entry turns out not to be trustworthy code. Entries that are certain (the
//! image entry, exports, direct call targets) are kept even when one of their
//! paths runs into something undecodable; that path simply ends and the
//! problem is recorded. Every other candidate must decode cleanly or is
//! rejected.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use iced_x86::{Instruction, OpKind};

use super::decode::{self, CodeMap, Flow};
use super::{DecodeIssue, Diagnostics, EntryKind, JumpTable, jumptable};
use crate::pe::Image;

/// Byte not claimed by anything yet.
pub(super) const FREE: u8 = 0;
/// First byte of a decoded instruction.
pub(super) const START: u8 = 1;
/// Non-first byte of a decoded instruction.
pub(super) const BODY: u8 = 2;
/// Byte of a jump table or switch index table.
pub(super) const TABLE: u8 = 3;

pub(super) struct Insn {
    pub ins: Instruction,
    pub flow: Flow,
}

impl Insn {
    pub fn len(&self) -> u32 {
        self.ins.len() as u32
    }
}

/// Origin of an entry, as tracked during discovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Seed {
    Function(EntryKind),
    /// Valid code right after a call that does not return; not a function.
    Dead,
}

pub(super) struct Engine<'a> {
    pub image: &'a Image,
    pub map: CodeMap,
    /// IAT slot RVA to import index.
    pub iat: HashMap<u32, usize>,
    /// Sorted RVAs of relocated dwords.
    pub relocs: Vec<u32>,
    pub noreturn_imports: HashSet<usize>,
    /// Function entries known not to return; calls to them have no successor.
    pub noreturn: HashSet<u32>,
    /// Per-RVA claim state (`FREE`, `START`, `BODY`, `TABLE`).
    pub kind: Vec<u8>,
    /// Loader structures named by the data directories.
    pub data_ranges: Vec<(u32, u32)>,
    pub insns: BTreeMap<u32, Insn>,
    pub entries: BTreeMap<u32, Seed>,
    pub tables: Vec<JumpTable>,
    pub diag: Diagnostics,
    /// Code addresses found in pointers (relocations, data, immediates).
    pub address_taken: BTreeSet<u32>,
    queue: Vec<(u32, EntryKind)>,
    /// Candidates already explored in strict mode, keyed by (entry, dead).
    tried: HashSet<(u32, bool)>,
}

#[derive(Default)]
struct Txn {
    insns: Vec<u32>,
    marked: Vec<(u32, u32)>,
    tables_before: usize,
    /// Earlier tables shortened by this transaction, with their old targets.
    truncated: Vec<(usize, Vec<u32>)>,
    /// Targets removed from this transaction's tables by a later-found guard.
    dropped_targets: Vec<u32>,
    calls: Vec<u32>,
    errors: Vec<(u32, &'static str)>,
}

impl<'a> Engine<'a> {
    pub fn new(image: &'a Image, noreturn_imports: HashSet<usize>, noreturn: HashSet<u32>) -> Self {
        let mut relocs = image.relocs.clone();
        relocs.sort_unstable();
        relocs.dedup();
        let mut kind = vec![FREE; image.data.len()];
        let data_ranges = header_data(image);
        for &(start, end) in &data_ranges {
            if let Some(bytes) = kind.get_mut(start as usize..end as usize) {
                bytes.fill(TABLE);
            }
        }
        Engine {
            image,
            map: CodeMap::new(image),
            iat: image.imports.iter().enumerate().map(|(i, import)| (import.iat_rva, i)).collect(),
            relocs,
            noreturn_imports,
            noreturn,
            kind,
            data_ranges,
            insns: BTreeMap::new(),
            entries: BTreeMap::new(),
            tables: Vec::new(),
            diag: Diagnostics::default(),
            address_taken: BTreeSet::new(),
            queue: Vec::new(),
            tried: HashSet::new(),
        }
    }

    pub fn has_reloc(&self, rva: u32) -> bool {
        self.relocs.binary_search(&rva).is_ok()
    }

    /// Runs discovery to a fixed point: certain seeds, then address-taken
    /// code, then the gap sweep, repeated while anything new turns up.
    pub fn run(&mut self) {
        if self.image.entry != 0 {
            self.queue.push((self.image.entry, EntryKind::ImageEntry));
        }
        for export in &self.image.exports {
            if export.forwarder.is_none() && self.map.contains(export.rva) {
                self.queue.push((export.rva, EntryKind::Export));
            }
        }
        self.drain();
        // Relocated dwords lying in unclaimed bytes of a code section are
        // considered last: until the code around them is known they may
        // just as well be the displacement of an undiscovered `jmp [table +
        // reg*4]` as an entry of a function-pointer table.
        for unplaced in [false, true] {
            loop {
                let before = self.entries.len();
                for (slot, target, kind) in self.pointer_candidates(unplaced) {
                    if slot.is_some_and(|slot| self.kind[slot as usize..slot as usize + 4].iter().any(|&k| k != FREE)) {
                        continue;
                    }
                    self.address_taken.insert(target);
                    self.add_entry(target, kind);
                    self.drain();
                }
                self.sweep();
                if self.entries.len() == before {
                    break;
                }
            }
        }
    }

    fn drain(&mut self) {
        while let Some((target, kind)) = self.queue.pop() {
            self.add_entry(target, kind);
        }
    }

    fn add_entry(&mut self, target: u32, kind: EntryKind) -> bool {
        if let Some(seed) = self.entries.get_mut(&target) {
            if Seed::Function(kind) < *seed {
                *seed = Seed::Function(kind);
            }
            return true;
        }
        if !self.map.contains(target) {
            return false;
        }
        match self.kind[target as usize] {
            START => {
                self.entries.insert(target, Seed::Function(kind));
                true
            }
            FREE => {
                let strict = !matches!(kind, EntryKind::ImageEntry | EntryKind::Export | EntryKind::CallTarget);
                self.explore_and_commit(target, Seed::Function(kind), strict)
            }
            _ => {
                if !self.tried.insert((target, false)) {
                    return false;
                }
                self.diag.misaligned_pointers += 1;
                if !matches!(kind, EntryKind::DataPointer | EntryKind::CodePointer) {
                    self.diag.issues.push(DecodeIssue {
                        function: target,
                        at: target,
                        reason: "entry inside an instruction or table".into(),
                    });
                }
                false
            }
        }
    }

    fn explore_and_commit(&mut self, entry: u32, seed: Seed, strict: bool) -> bool {
        if strict && !self.tried.insert((entry, seed == Seed::Dead)) {
            return false;
        }
        let txn = self.explore(entry, strict);
        if strict && !txn.errors.is_empty() {
            let (at, reason) = txn.errors[0];
            self.diag.rejections.push(DecodeIssue { function: entry, at, reason: reason.into() });
            self.rollback(txn);
            self.diag.rejected_candidates += 1;
            return false;
        }
        for &(at, reason) in &txn.errors {
            self.diag.issues.push(DecodeIssue { function: entry, at, reason: reason.into() });
        }
        self.entries.insert(entry, seed);
        for &call in &txn.calls {
            self.queue.push((call, EntryKind::CallTarget));
        }
        for &target in &txn.dropped_targets {
            self.address_taken.insert(target);
            self.queue.push((target, EntryKind::CodePointer));
        }
        true
    }

    fn rollback(&mut self, txn: Txn) {
        for at in txn.insns {
            if let Some(insn) = self.insns.remove(&at) {
                self.kind[at as usize..(at + insn.len()) as usize].fill(FREE);
            }
        }
        for (start, end) in txn.marked {
            self.kind[start as usize..end as usize].fill(FREE);
        }
        for (index, targets) in txn.truncated.into_iter().rev() {
            if index < txn.tables_before {
                self.tables[index].targets = targets;
            }
        }
        self.tables.truncate(txn.tables_before);
    }

    /// Decodes everything reachable from `entry` without following calls.
    /// In strict mode exploration stops at the first error.
    fn explore(&mut self, entry: u32, strict: bool) -> Txn {
        let mut txn = Txn { tables_before: self.tables.len(), ..Txn::default() };
        let mut work = vec![entry];
        while let Some(at) = work.pop() {
            if strict && !txn.errors.is_empty() {
                break;
            }
            if let Err(reason) = self.visit(at, strict, &mut txn, &mut work) {
                txn.errors.push((at, reason));
            }
        }
        // Entries cut from a table remain address-taken code.
        for index in txn.tables_before..self.tables.len() {
            let dropped = jumptable::refine(self, index);
            txn.dropped_targets.extend(dropped);
        }
        txn
    }

    fn visit(&mut self, at: u32, strict: bool, txn: &mut Txn, work: &mut Vec<u32>) -> Result<(), &'static str> {
        if !self.map.contains(at) {
            return Err("flow leaves the code sections");
        }
        match self.kind[at as usize] {
            START => return Ok(()),
            FREE => {}
            TABLE => return Err("flow runs into a jump table"),
            _ => return Err("flow enters the middle of an instruction"),
        }
        let ins = decode::decode_at(self.image, &self.map, at).ok_or("invalid instruction")?;
        let len = ins.len() as u32;
        if self.kind[(at + 1) as usize..(at + len) as usize].iter().any(|&k| k != FREE) {
            return Err("instruction overlaps other code or data");
        }
        let mut flow = decode::classify(&ins, self.image.base, &self.iat);
        if let Some(reason) = decode::implausible(&ins, &self.image.data[at as usize..(at + len) as usize]) {
            // Port I/O and `int n` do occur in the CRT (`_inp`, the FDIV
            // workaround); in a function known to be real they are kept as
            // instructions that always fault.
            if strict || !decode::faults(&ins) {
                return Err(reason);
            }
            self.diag.faulting.push(at);
            flow = Flow::Trap;
        }
        self.kind[at as usize] = START;
        self.kind[(at + 1) as usize..(at + len) as usize].fill(BODY);
        self.insns.insert(at, Insn { ins, flow });
        txn.insns.push(at);

        let next = at + len;
        match flow {
            Flow::Next | Flow::IndirectCall => work.push(next),
            Flow::CallNext => {
                self.diag.call_next += 1;
                work.push(next);
            }
            Flow::Branch(target) => {
                work.push(next);
                work.push(target);
            }
            Flow::Jump(target) => work.push(target),
            Flow::Call(target) => {
                if !self.map.contains(target) {
                    return Err("call target outside the code sections");
                }
                if self.is_noreturn_thunk(target) {
                    self.noreturn.insert(target);
                }
                txn.calls.push(target);
                if !self.noreturn.contains(&target) {
                    work.push(next);
                }
            }
            Flow::ImportCall(import) => {
                if !self.noreturn_imports.contains(&import) {
                    work.push(next);
                }
            }
            Flow::IndirectJump => match jumptable::recover(self, at) {
                Ok(Some(table)) => self.add_table(at, table, txn, work)?,
                Ok(None) => {}
                Err(_) => self.diag.unbounded_tables.push(at),
            },
            Flow::Breakpoint => {
                if strict {
                    return Err("flow reaches int3");
                }
            }
            Flow::Return | Flow::ImportJump(_) | Flow::Trap | Flow::Table(_) => {}
        }
        Ok(())
    }

    fn add_table(&mut self, site: u32, table: JumpTable, txn: &mut Txn, work: &mut Vec<u32>) -> Result<(), &'static str> {
        let entries = table.entries();
        let mut ranges = vec![(entries.start, entries.end)];
        if let Some(index_table) = table.index_table {
            ranges.push((index_table, index_table + table.indices.len() as u32));
        }
        for &(start, end) in &ranges {
            let bytes = self.kind.get(start as usize..end as usize).ok_or("jump table outside the image")?;
            if bytes.iter().any(|&k| k == START || k == BODY) {
                return Err("jump table overlaps code");
            }
        }
        for index in 0..self.tables.len() {
            let known = self.tables[index].entries();
            if known.start < entries.start && entries.start < known.end {
                let targets = self.tables[index].targets.clone();
                self.tables[index].targets.truncate(((entries.start - known.start) / 4) as usize);
                self.diag.truncated_tables.push(self.tables[index].site);
                txn.truncated.push((index, targets));
            }
        }
        for (start, end) in ranges {
            // A table shared by two dispatch sites is already marked.
            if self.kind[start as usize..end as usize].iter().all(|&k| k == FREE) {
                self.kind[start as usize..end as usize].fill(TABLE);
                txn.marked.push((start, end));
            }
        }
        for &target in &table.targets {
            if !self.map.contains(target) {
                return Err("jump table target outside the code sections");
            }
            work.push(target);
        }
        let index = self.tables.len();
        self.tables.push(table);
        if let Some(insn) = self.insns.get_mut(&site) {
            insn.flow = Flow::Table(index);
        }
        Ok(())
    }

    /// Whether `rva` belongs to a known table or loader structure. A table
    /// that `from` (the start of a table being recovered) lies strictly
    /// inside is considered to end at `from`: tables bounded only by their
    /// relocations run on into the next table of the same function.
    pub fn is_claimed_data(&self, rva: u32, from: u32) -> bool {
        let inside = |start: u32, end: u32| start <= rva && rva < end;
        self.data_ranges.iter().any(|&(start, end)| inside(start, end))
            || self.tables.iter().any(|table| {
                let entries = table.entries();
                let end = if entries.start < from && from < entries.end { from } else { entries.end };
                inside(entries.start, end)
                    || table.index_table.is_some_and(|index| inside(index, index + table.indices.len() as u32))
            })
    }

    /// Whether `target` is a `jmp dword ptr [iat_slot]` thunk to an import
    /// that never returns. Checked on the bytes so that it holds before the
    /// thunk itself has been explored.
    fn is_noreturn_thunk(&self, target: u32) -> bool {
        let Some(ins) = decode::decode_at(self.image, &self.map, target) else { return false };
        matches!(decode::classify(&ins, self.image.base, &self.iat), Flow::ImportJump(import)
            if self.noreturn_imports.contains(&import))
    }

    /// Start of the decoded instruction covering `rva`.
    pub fn insn_containing(&self, rva: u32) -> Option<u32> {
        let (&at, insn) = self.insns.range(..=rva).next_back()?;
        (rva < at + insn.len()).then_some(at)
    }

    /// Code addresses whose address is taken: relocated dwords in data
    /// sections and in instruction immediates, or, for images without
    /// relocations, aligned dwords and immediates that look like code
    /// addresses.
    ///
    /// Each candidate carries the slot when it lies in unclaimed code-section
    /// bytes (only returned when `unplaced` is set).
    fn pointer_candidates(&mut self, unplaced: bool) -> Vec<(Option<u32>, u32, EntryKind)> {
        let mut out = Vec::new();
        let base = self.image.base;
        if !self.relocs.is_empty() {
            for &slot in &self.relocs {
                let Ok(value) = self.image.u32(slot) else { continue };
                let target = value.wrapping_sub(base);
                if !self.map.contains(target) {
                    continue;
                }
                if !self.map.contains(slot) {
                    out.push((None, target, EntryKind::DataPointer));
                    continue;
                }
                match self.kind[slot as usize] {
                    START | BODY => {
                        let Some(at) = self.insn_containing(slot) else { continue };
                        let ins = &self.insns[&at].ins;
                        if immediate_at(ins, at, slot) {
                            out.push((None, target, EntryKind::CodePointer));
                        }
                    }
                    FREE if unplaced => out.push((Some(slot), target, EntryKind::CodePointer)),
                    _ => {}
                }
            }
        } else {
            for section in self.image.sections.iter().filter(|s| !s.is_code()) {
                let end = (section.rva + section.virtual_size.max(section.raw_size)).min(self.image.data.len() as u32);
                let mut slot = section.rva;
                while slot + 4 <= end {
                    let target = self.image.u32(slot).unwrap_or(0).wrapping_sub(base);
                    if self.map.contains(target) {
                        out.push((None, target, EntryKind::DataPointer));
                    }
                    slot += 4;
                }
            }
            for insn in self.insns.values() {
                for i in 0..insn.ins.op_count() {
                    if insn.ins.op_kind(i) == OpKind::Immediate32 {
                        let target = insn.ins.immediate32().wrapping_sub(base);
                        if self.map.contains(target) {
                            out.push((None, target, EntryKind::CodePointer));
                        }
                    }
                }
            }
        }
        out.sort_unstable_by_key(|&(slot, target, kind)| (target, kind, slot));
        out.dedup_by_key(|&mut (_, target, _)| target);
        out
    }

    /// Looks for functions in bytes nothing reached. A candidate must start
    /// at a plausible boundary (after padding or a block terminator, or on a
    /// strong prologue pattern) and decode cleanly.
    fn sweep(&mut self) {
        let ranges = self.map.ranges.clone();
        for (start, end) in ranges {
            let mut at = start;
            while at < end {
                if self.kind[at as usize] != FREE {
                    at += 1;
                    continue;
                }
                let mut run_end = at;
                while run_end < end && self.kind[run_end as usize] == FREE {
                    run_end += 1;
                }
                self.sweep_run(at, run_end);
                at = run_end;
            }
        }
    }

    fn sweep_run(&mut self, start: u32, end: u32) {
        let mut at = start;
        while at < end {
            let before = at;
            at = self.skip_padding(at, end);
            if at >= end {
                return;
            }
            if self.kind[at as usize] != FREE {
                at += 1;
                continue;
            }
            if self.try_sweep_candidate(at, end, at != before) {
                self.drain();
                continue;
            }
            at += 1;
            while at < end
                && self.kind[at as usize] == FREE
                && !self.is_boundary(at)
                && !decode::strong_prologue(&self.image.data[at as usize..end as usize])
            {
                at += 1;
            }
        }
    }

    fn try_sweep_candidate(&mut self, at: u32, end: u32, after_padding: bool) -> bool {
        let bytes = &self.image.data[at as usize..end as usize];
        if (after_padding || self.is_boundary(at) || decode::strong_prologue(bytes))
            && self.explore_and_commit(at, Seed::Function(EntryKind::Unreferenced), true)
        {
            return true;
        }
        self.ends_with_noreturn_call(at) && self.explore_and_commit(at, Seed::Dead, true)
    }

    /// Whether a function could plausibly start at `at`: at the start of a
    /// section, right after padding, or right after an instruction that does
    /// not fall through.
    fn is_boundary(&self, at: u32) -> bool {
        if self.map.ranges.iter().any(|&(start, _)| start == at) {
            return true;
        }
        let prev = at as usize - 1;
        if self.kind[prev] == FREE {
            return matches!(self.image.data[prev], 0xcc | 0x90 | 0x00);
        }
        match self.insns.range(..at).next_back() {
            Some((&start, insn)) if start + insn.len() == at => !insn.flow.falls_through(),
            _ => true,
        }
    }

    pub fn skip_padding(&self, mut at: u32, end: u32) -> u32 {
        while at < end && self.kind[at as usize] == FREE {
            let bytes = &self.image.data[at as usize..end as usize];
            let len = match bytes {
                [0, ..] => 1,
                _ => match decode::padding_len(bytes) {
                    Some(len) if at + len as u32 <= end => len as u32,
                    _ => break,
                },
            };
            at += len;
        }
        at
    }

    fn ends_with_noreturn_call(&self, at: u32) -> bool {
        match self.insns.range(..at).next_back() {
            Some((&start, insn)) if start + insn.len() == at => match insn.flow {
                Flow::Call(target) => self.noreturn.contains(&target),
                Flow::ImportCall(import) => self.noreturn_imports.contains(&import),
                _ => false,
            },
            _ => false,
        }
    }
}

/// RVA ranges of the loader's data structures named by the optional header's
/// data directories: export, import, IAT, debug, TLS, load configuration and
/// the like, plus the import lookup tables, import names and debug records
/// they point to. Microsoft's own DLLs place several of these inside `.text`.
pub(super) fn header_data(image: &Image) -> Vec<(u32, u32)> {
    const SECURITY: usize = 4;
    const IMPORT: usize = 1;
    const DEBUG: usize = 6;
    const BOUND_IMPORT: usize = 11;
    let mut out = Vec::new();
    let read = |rva: u32| image.u32(rva).ok();
    let Some(pe) = read(0x3c) else { return out };
    let opt = pe + 24;
    let Some(count) = read(opt + 92) else { return out };
    for index in 0..count.min(16) as usize {
        let (Some(rva), Some(size)) = (read(opt + 96 + 8 * index as u32), read(opt + 100 + 8 * index as u32)) else {
            continue;
        };
        if rva == 0 || size == 0 || index == SECURITY || index == BOUND_IMPORT {
            continue;
        }
        out.push((rva, rva.saturating_add(size)));
        if index == DEBUG {
            for entry in (rva..rva.saturating_add(size)).step_by(28) {
                if let (Some(len), Some(data)) = (read(entry + 16), read(entry + 20)) {
                    if data != 0 {
                        out.push((data, data.saturating_add(len)));
                    }
                }
            }
        }
        if index == IMPORT {
            import_names(image, rva, &mut out);
        }
    }
    out
}

/// Lookup tables, DLL names and hint/name entries of the import directory.
fn import_names(image: &Image, directory: u32, out: &mut Vec<(u32, u32)>) {
    let read = |rva: u32| image.u32(rva).ok();
    let cstr_end = |rva: u32| -> Option<u32> {
        let tail = image.data.get(rva as usize..)?;
        Some(rva + tail.iter().position(|&b| b == 0)? as u32 + 1)
    };
    let mut descriptor = directory;
    while let (Some(lookup), Some(name), Some(iat)) = (read(descriptor), read(descriptor + 12), read(descriptor + 16)) {
        if name == 0 && iat == 0 {
            break;
        }
        if let Some(end) = cstr_end(name) {
            out.push((name, end));
        }
        for table in [lookup, iat] {
            if table == 0 {
                continue;
            }
            let mut slot = table;
            while let Some(thunk) = read(slot) {
                slot += 4;
                if thunk == 0 {
                    break;
                }
                if thunk & 0x8000_0000 == 0 && table == lookup {
                    if let Some(end) = cstr_end(thunk + 2) {
                        out.push((thunk, end + (end - thunk) % 2));
                    }
                }
            }
            out.push((table, slot));
        }
        descriptor += 20;
    }
}

/// Whether the relocated dword at `slot` is the 32-bit immediate operand of
/// the instruction at `at` (immediates are always encoded last).
fn immediate_at(ins: &Instruction, at: u32, slot: u32) -> bool {
    slot + 4 == at + ins.len() as u32 && (0..ins.op_count()).any(|i| ins.op_kind(i) == OpKind::Immediate32)
}
