//! Whole-module lifting with a naive function split, used to measure how
//! much of a real module the lifter handles.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use cranelift_module::FuncId;
use iced_x86::{Decoder, DecoderOptions, FlowControl, OpKind};

use super::{Block, Function, JitLifter, LiftInput, LiftReport, MapResolver, guest_symbol};
use crate::pe::Image;

/// One function of a [`ModuleSurvey`].
pub struct SurveyedFunction {
    pub entry: u32,
    pub end: u32,
    /// Export name, when the function starts at an export.
    pub name: Option<String>,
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
        }
        for f in self.functions.iter().filter(|f| f.error.is_some()).take(10) {
            let _ = writeln!(s, "failed {:#010x}: {}", f.entry, f.error.as_deref().unwrap_or(""));
        }
        s
    }
}

/// Splits a module into functions naively: functions start at exports in
/// code sections, at the entry point and at direct call targets found by
/// decoding from those starts; each runs to the next start or the end of
/// its section.
pub fn naive_functions(image: &Image) -> Vec<(Function, Option<String>)> {
    let base = image.base;
    let in_code = |va: u32| {
        va.checked_sub(base).and_then(|rva| image.section_at(rva)).is_some_and(|s| s.is_code())
    };
    let mut starts: BTreeMap<u32, Option<String>> = BTreeMap::new();
    for export in &image.exports {
        let va = base.wrapping_add(export.rva);
        if export.forwarder.is_none() && in_code(va) {
            let name = export.name.clone().or_else(|| Some(format!("#{}", export.ordinal)));
            starts.insert(va, name);
        }
    }
    if image.entry != 0 && in_code(base + image.entry) {
        starts.entry(base + image.entry).or_insert(None);
    }
    // Call targets discovered from the current split can reveal more code.
    for _ in 0..4 {
        let mut found = Vec::new();
        for (function, _) in ranges(image, &starts) {
            let block = function.blocks[0];
            let offset = (block.start - base) as usize;
            let len = (block.end - block.start) as usize;
            let Some(bytes) = image.data.get(offset..offset + len) else { continue };
            let mut decoder = Decoder::with_ip(32, bytes, u64::from(block.start), DecoderOptions::NONE);
            for ins in &mut decoder {
                if ins.flow_control() == FlowControl::Call && ins.op_kind(0) == OpKind::NearBranch32 {
                    let target = ins.near_branch32();
                    if in_code(target) && !starts.contains_key(&target) {
                        found.push(target);
                    }
                }
            }
        }
        if found.is_empty() {
            break;
        }
        for target in found {
            starts.entry(target).or_insert(None);
        }
    }
    ranges(image, &starts)
}

fn ranges(image: &Image, starts: &BTreeMap<u32, Option<String>>) -> Vec<(Function, Option<String>)> {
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

/// Lifts every function of [`naive_functions`] into `jit`, loaded at the
/// image's preferred base. Calls between them resolve to each other's
/// [`guest_symbol`]; everything else goes through dispatch.
pub fn lift_module(jit: &mut JitLifter, image: &Image) -> ModuleSurvey {
    let functions = naive_functions(image);
    let mut resolver = MapResolver::default();
    for (f, _) in &functions {
        resolver.functions.insert(f.entry, guest_symbol(f.entry));
    }
    let tables = HashMap::new();
    let started = Instant::now();
    let mut surveyed = Vec::with_capacity(functions.len());
    for (function, name) in functions {
        let input = LiftInput { function: &function, code: &image.data, code_base: image.base, switch_tables: &tables };
        let end = function.blocks[0].end;
        let entry = function.entry;
        match jit.lift(&input, &resolver, &guest_symbol(entry)) {
            Ok(lifted) => surveyed.push(SurveyedFunction {
                entry,
                end,
                name,
                id: Some(lifted.id),
                report: lifted.report,
                code_size: lifted.code_size,
                error: None,
            }),
            Err(e) => surveyed.push(SurveyedFunction {
                entry,
                end,
                name,
                id: None,
                report: LiftReport::default(),
                code_size: 0,
                error: Some(format!("{e:#}")),
            }),
        }
    }
    ModuleSurvey { functions: surveyed, elapsed: started.elapsed() }
}
