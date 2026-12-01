//! Whole-module lifting with a naive function split, used to measure how
//! much of a real module the lifter handles.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use cranelift_module::FuncId;
use iced_x86::{FlowControl, OpKind, Register};

use super::cfg::decode_reachable;
use super::{
    Block, Function, JitLifter, LiftInput, LiftReport, MapResolver, flag_returning_call_targets, guest_symbol,
};
use crate::pe::Image;

/// One function of a [`ModuleSurvey`].
#[allow(dead_code, reason = "fields beyond the summary are read by tests and callers running the code")]
pub struct SurveyedFunction {
    pub entry: u32,
    pub end: u32,
    /// Names of the exports at the entry point.
    pub names: Vec<String>,
    /// Present when translation succeeded.
    pub id: Option<FuncId>,
    pub report: LiftReport,
    pub code_size: u32,
    pub error: Option<String>,
}

pub struct ModuleSurvey {
    pub functions: Vec<SurveyedFunction>,
    /// Translation and compilation time, without finalization.
    pub elapsed: Duration,
}

impl ModuleSurvey {
    pub fn clean(&self) -> usize {
        self.functions.iter().filter(|f| f.error.is_none() && f.report.is_clean()).count()
    }

    pub fn with_traps(&self) -> usize {
        self.functions.iter().filter(|f| f.error.is_none() && !f.report.is_clean()).count()
    }

    pub fn failed(&self) -> usize {
        self.functions.iter().filter(|f| f.error.is_some()).count()
    }

    pub fn instructions(&self) -> usize {
        self.functions.iter().map(|f| f.report.instructions).sum()
    }

    pub fn code_bytes(&self) -> u64 {
        self.functions.iter().map(|f| u64::from(f.code_size)).sum()
    }

    /// Mnemonics lifted as `unimplemented_instruction` calls, most frequent
    /// first; undecodable bytes count as `(invalid)`.
    pub fn histogram(&self) -> Vec<(String, usize)> {
        let mut counts: HashMap<String, usize> = HashMap::new();
        for f in &self.functions {
            for (_, m) in &f.report.unimplemented {
                *counts.entry(m.clone()).or_default() += 1;
            }
            if !f.report.invalid.is_empty() {
                *counts.entry("(invalid)".to_string()).or_default() += f.report.invalid.len();
            }
        }
        let mut list: Vec<_> = counts.into_iter().collect();
        list.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        list
    }

    pub fn summary(&self) -> String {
        let mut s = String::new();
        let _ = writeln!(
            s,
            "{} functions: {} clean, {} with trapped instructions, {} failed",
            self.functions.len(),
            self.clean(),
            self.with_traps(),
            self.failed()
        );
        let _ = writeln!(
            s,
            "{} guest instructions -> {} bytes of host code in {:.2?}",
            self.instructions(),
            self.code_bytes(),
            self.elapsed
        );
        let histogram = self.histogram();
        if !histogram.is_empty() {
            let line: Vec<String> = histogram.iter().map(|(m, n)| format!("{m} {n}")).collect();
            let _ = writeln!(s, "trapped: {}", line.join(", "));
            let sites: Vec<String> = self
                .functions
                .iter()
                .flat_map(|f| f.report.unimplemented.iter().map(move |(at, m)| format!("{m}@{at:#x} (in {:#x})", f.entry)))
                .take(12)
                .collect();
            let _ = writeln!(s, "trap sites: {}", sites.join(", "));
        }
        for f in self.functions.iter().filter(|f| f.error.is_some()).take(10) {
            let _ = writeln!(s, "failed {:#010x}: {}", f.entry, f.error.as_deref().unwrap_or(""));
        }
        s
    }
}

/// Splits a module into functions naively: functions start at exports in
/// code sections, at the entry point, and at targets found by decoding from
/// those starts: direct calls, and direct jumps that leave the range they
/// are in (code chunks placed apart from their function, which a jump then
/// reaches as a tail call). Each function runs to the next start or the end
/// of its section.
pub fn naive_functions(image: &Image) -> Vec<(Function, Vec<String>)> {
    let base = image.base;
    let in_code = |va: u32| {
        va.checked_sub(base).and_then(|rva| image.section_at(rva)).is_some_and(|s| s.is_code())
    };
    // Start address to the export names there (aliases share an address).
    let mut starts: BTreeMap<u32, Vec<String>> = BTreeMap::new();
    for export in &image.exports {
        let va = base.wrapping_add(export.rva);
        if export.forwarder.is_none() && in_code(va) {
            let name = export.name.clone().unwrap_or_else(|| format!("#{}", export.ordinal));
            starts.entry(va).or_default().push(name);
        }
    }
    if image.entry != 0 && in_code(base + image.entry) {
        starts.entry(base + image.entry).or_default();
    }
    // Targets discovered from the current split can reveal more code.
    for _ in 0..8 {
        let mut found = Vec::new();
        for (function, _) in ranges(image, &starts) {
            let block = function.blocks[0];
            let outside = |t: u32| t < block.start || t >= block.end;
            let tables = find_switch_tables(image, &function);
            let input = LiftInput {
                function: &function,
                code: &image.data,
                code_base: base,
                switch_tables: &tables,
                resume_points: &[],
            };
            let mut targets: Vec<u32> = tables.values().flatten().copied().filter(|&t| outside(t)).collect();
            for ins in decode_reachable(&input) {
                if ins.op_count() == 0 || ins.op_kind(0) != OpKind::NearBranch32 {
                    continue;
                }
                let target = ins.near_branch32();
                match ins.flow_control() {
                    FlowControl::Call => targets.push(target),
                    FlowControl::UnconditionalBranch | FlowControl::ConditionalBranch if outside(target) => {
                        targets.push(target)
                    }
                    _ => {}
                }
            }
            found.extend(targets.into_iter().filter(|&t| in_code(t) && !starts.contains_key(&t)));
        }
        if found.is_empty() {
            break;
        }
        for target in found {
            starts.entry(target).or_default();
        }
    }
    ranges(image, &starts)
}

fn ranges(image: &Image, starts: &BTreeMap<u32, Vec<String>>) -> Vec<(Function, Vec<String>)> {
    let base = image.base;
    let addrs: Vec<u32> = starts.keys().copied().collect();
    let mut out = Vec::new();
    for (i, &start) in addrs.iter().enumerate() {
        let Some(section) = image.section_at(start - base) else { continue };
        let section_end = base + section.rva + section.virtual_size.max(section.raw_size);
        let end = addrs.get(i + 1).copied().unwrap_or(section_end).min(section_end);
        let function = Function { entry: start, blocks: vec![Block { start, end }] };
        out.push((function, starts[&start].clone()));
    }
    out
}

/// Finds `jmp [index*4 + table]` instructions in a function and reads their
/// tables naively: entries are taken while they point into a code section.
pub fn find_switch_tables(image: &Image, function: &Function) -> HashMap<u32, Vec<u32>> {
    let inside = |va: u32| {
        va.checked_sub(image.base).and_then(|rva| image.section_at(rva)).is_some_and(|s| s.is_code())
    };
    let mut tables: HashMap<u32, Vec<u32>> = HashMap::new();
    // New tables add decoding roots, which can reveal more tables.
    loop {
        let input = LiftInput {
            function,
            code: &image.data,
            code_base: image.base,
            switch_tables: &tables,
            resume_points: &[],
        };
        let mut found = Vec::new();
        for ins in decode_reachable(&input) {
            let is_table_jump = ins.flow_control() == FlowControl::IndirectBranch
                && ins.op_kind(0) == OpKind::Memory
                && ins.memory_base() == Register::None
                && ins.memory_index() != Register::None
                && ins.memory_index_scale() == 4;
            if !is_table_jump || tables.contains_key(&ins.ip32()) {
                continue;
            }
            // Unused leading entries (index 0 of a table indexed from 1, for
            // example) may hold anything; they are kept as read, so the
            // lifted code dispatches to them as the hardware would jump.
            let mut targets = Vec::new();
            let mut valid = false;
            let mut at = ins.memory_displacement32();
            while targets.len() < 1024 {
                let Ok(t) = image.u32(at.wrapping_sub(image.base)) else { break };
                if inside(t) {
                    valid = true;
                } else if valid || targets.len() >= 4 {
                    break;
                }
                targets.push(t);
                at = at.wrapping_add(4);
            }
            if valid {
                found.push((ins.ip32(), targets));
            }
        }
        if found.is_empty() {
            return tables;
        }
        tables.extend(found);
    }
}

/// Lifts every function of [`naive_functions`] into `jit`, loaded at the
/// image's preferred base. Calls between them resolve to each other's
/// [`guest_symbol`]; everything else goes through dispatch.
pub fn lift_module(jit: &mut JitLifter, image: &Image) -> ModuleSurvey {
    let functions = naive_functions(image);
    let mut resolver = MapResolver::default();
    let mut all_tables = Vec::with_capacity(functions.len());
    for (f, _) in &functions {
        resolver.functions.insert(f.entry, guest_symbol(f.entry));
        let tables = find_switch_tables(image, f);
        let input = LiftInput {
            function: f,
            code: &image.data,
            code_base: image.base,
            switch_tables: &tables,
            resume_points: &[],
        };
        if let Ok(targets) = flag_returning_call_targets(&input) {
            resolver.flag_returning.extend(targets);
        }
        all_tables.push(tables);
    }
    let started = Instant::now();
    let mut surveyed = Vec::with_capacity(functions.len());
    for ((function, names), tables) in functions.into_iter().zip(all_tables) {
        let input = LiftInput {
            function: &function,
            code: &image.data,
            code_base: image.base,
            switch_tables: &tables,
            resume_points: &[],
        };
        let end = function.blocks[0].end;
        let entry = function.entry;
        match jit.lift(&input, &resolver, &guest_symbol(entry)) {
            Ok(lifted) => surveyed.push(SurveyedFunction {
                entry,
                end,
                names,
                id: Some(lifted.id),
                report: lifted.report,
                code_size: lifted.code_size,
                error: None,
            }),
            Err(e) => surveyed.push(SurveyedFunction {
                entry,
                end,
                names,
                id: None,
                report: LiftReport::default(),
                code_size: 0,
                error: Some(format!("{e:#}")),
            }),
        }
    }
    ModuleSurvey { functions: surveyed, elapsed: started.elapsed() }
}
