//! Assembles the [`Analysis`] from a finished discovery run: byte coverage,
//! call classification and the instruction feature histogram.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

use iced_x86::{CpuidFeature, Instruction, Mnemonic, OpKind, Register};
use serde::Serialize;

use super::cfg::{self, Graph};
use super::decode::{self, Flow};
use super::discover::{Engine, Seed, TABLE};
use super::{Analysis, CallKind, CallSite, Coverage, EntryKind, Range};
use crate::pe::Image;

const UNKNOWN: u8 = 0;
const CODE: u8 = 1;
const DATA: u8 = 2;
const DEAD: u8 = 3;
const PADDING: u8 = 4;

/// Instruction counts by ISA extension and by mnemonic.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Features {
    pub instructions: u64,
    pub x87: u64,
    pub mmx: u64,
    pub sse: u64,
    pub sse2: u64,
    pub amd_3dnow: u64,
    pub amd_3dnow_ext: u64,
    pub cmov: u64,
    /// `movs`/`stos`/`lods`/`scas`/`cmps`/`ins`/`outs`.
    pub string_ops: u64,
    /// String operations with a `rep`/`repe`/`repne` prefix.
    pub rep_string_ops: u64,
    /// Memory operands with an `fs:` override (TEB and SEH chain access).
    pub fs_segment: u64,
    pub lock_prefix: u64,
    pub privileged: u64,
    /// Instructions a lifter must special-case, by mnemonic.
    pub notable: BTreeMap<String, u64>,
    pub mnemonics: BTreeMap<String, u64>,
}

const NOTABLE: &[Mnemonic] = &[
    Mnemonic::Cpuid,
    Mnemonic::Rdtsc,
    Mnemonic::Int3,
    Mnemonic::Ud2,
    Mnemonic::Enter,
    Mnemonic::Pushfd,
    Mnemonic::Popfd,
    Mnemonic::Pushad,
    Mnemonic::Popad,
    Mnemonic::Lahf,
    Mnemonic::Sahf,
    Mnemonic::Xlatb,
    Mnemonic::Bswap,
    Mnemonic::Cmpxchg,
    Mnemonic::Cmpxchg8b,
    Mnemonic::Xadd,
    Mnemonic::Xchg,
    Mnemonic::Bt,
    Mnemonic::Bts,
    Mnemonic::Btr,
    Mnemonic::Btc,
    Mnemonic::Bsf,
    Mnemonic::Bsr,
    Mnemonic::Shld,
    Mnemonic::Shrd,
    Mnemonic::Fldcw,
    Mnemonic::Fnstcw,
    Mnemonic::Fnstsw,
    Mnemonic::Fnclex,
    Mnemonic::Fninit,
    Mnemonic::Fnsave,
    Mnemonic::Frstor,
    Mnemonic::Fnstenv,
    Mnemonic::Fldenv,
    Mnemonic::Fxsave,
    Mnemonic::Fxrstor,
    Mnemonic::Ldmxcsr,
    Mnemonic::Stmxcsr,
    Mnemonic::Emms,
    Mnemonic::Femms,
    Mnemonic::Wait,
    Mnemonic::Prefetch,
    Mnemonic::Prefetchw,
    Mnemonic::Prefetchnta,
    Mnemonic::Prefetcht0,
    Mnemonic::Prefetcht1,
    Mnemonic::Prefetcht2,
    Mnemonic::Sfence,
    Mnemonic::Lfence,
    Mnemonic::Mfence,
    Mnemonic::Pause,
    Mnemonic::Fsin,
    Mnemonic::Fcos,
    Mnemonic::Fsincos,
    Mnemonic::Fptan,
    Mnemonic::Fpatan,
    Mnemonic::F2xm1,
    Mnemonic::Fyl2x,
    Mnemonic::Fscale,
    Mnemonic::Fprem,
    Mnemonic::Fprem1,
    Mnemonic::Frndint,
    Mnemonic::Fxtract,
    Mnemonic::Fbld,
    Mnemonic::Fbstp,
];

impl Features {
    pub fn count(&mut self, ins: &Instruction) {
        self.instructions += 1;
        let features = ins.cpuid_features();
        let has = |f: CpuidFeature| features.contains(&f);
        if has(CpuidFeature::FPU) || has(CpuidFeature::FPU287) || has(CpuidFeature::FPU387) {
            self.x87 += 1;
        }
        self.mmx += u64::from(has(CpuidFeature::MMX));
        self.sse += u64::from(has(CpuidFeature::SSE));
        self.sse2 += u64::from(has(CpuidFeature::SSE2));
        self.amd_3dnow += u64::from(has(CpuidFeature::D3NOW));
        self.amd_3dnow_ext += u64::from(has(CpuidFeature::D3NOWEXT));
        self.cmov += u64::from(has(CpuidFeature::CMOV));
        let string = (0..ins.op_count()).any(|i| {
            matches!(
                ins.op_kind(i),
                OpKind::MemorySegSI | OpKind::MemorySegESI | OpKind::MemoryESDI | OpKind::MemoryESEDI
            )
        });
        if string {
            self.string_ops += 1;
            self.rep_string_ops += u64::from(ins.has_rep_prefix() || ins.has_repne_prefix());
        }
        self.fs_segment += u64::from(ins.segment_prefix() == Register::FS);
        self.lock_prefix += u64::from(ins.has_lock_prefix());
        self.privileged += u64::from(ins.is_privileged());
        let mnemonic = ins.mnemonic();
        if NOTABLE.contains(&mnemonic) {
            *self.notable.entry(format!("{mnemonic:?}").to_lowercase()).or_default() += 1;
        }
        *self.mnemonics.entry(format!("{mnemonic:?}").to_lowercase()).or_default() += 1;
    }

    pub fn add(&mut self, other: &Features) {
        self.instructions += other.instructions;
        self.x87 += other.x87;
        self.mmx += other.mmx;
        self.sse += other.sse;
        self.sse2 += other.sse2;
        self.amd_3dnow += other.amd_3dnow;
        self.amd_3dnow_ext += other.amd_3dnow_ext;
        self.cmov += other.cmov;
        self.string_ops += other.string_ops;
        self.rep_string_ops += other.rep_string_ops;
        self.fs_segment += other.fs_segment;
        self.lock_prefix += other.lock_prefix;
        self.privileged += other.privileged;
        for (name, count) in &other.notable {
            *self.notable.entry(name.clone()).or_default() += count;
        }
        for (name, count) in &other.mnemonics {
            *self.mnemonics.entry(name.clone()).or_default() += count;
        }
    }
}

pub(super) fn finish(engine: &Engine, graph: &Graph, passes: usize) -> Analysis {
    let register_imports = graph.register_imports(engine);

    let mut calls = Vec::new();
    let mut import_jumps = Vec::new();
    let mut indirect_jumps = Vec::new();
    let mut features = Features::default();
    for &at in &graph.code {
        let insn = &engine.insns[&at];
        features.count(&insn.ins);
        let kind = match insn.flow {
            Flow::Call(target) => match engine.insns.get(&target).map(|t| t.flow) {
                Some(Flow::ImportJump(import)) => CallKind::ImportThunk(import),
                _ => CallKind::Direct(target),
            },
            Flow::ImportCall(import) => CallKind::Import(import),
            Flow::IndirectCall => match register_imports.get(&at) {
                Some(&import) => CallKind::ImportRegister(import),
                None => CallKind::Indirect,
            },
            Flow::ImportJump(import) => {
                import_jumps.push((at, import));
                continue;
            }
            Flow::IndirectJump => {
                match register_imports.get(&at) {
                    Some(&import) => import_jumps.push((at, import)),
                    None => indirect_jumps.push(at),
                }
                continue;
            }
            _ => continue,
        };
        calls.push(CallSite { site: at, kind });
    }

    let (coverage, unexplained, dead_code) = coverage(engine, graph);

    let entry_kinds: BTreeMap<u32, EntryKind> = engine
        .entries
        .iter()
        .filter_map(|(&entry, &seed)| match seed {
            Seed::Function(kind) => Some((entry, kind)),
            Seed::Dead => None,
        })
        .collect();
    let mut noreturn: Vec<u32> = engine.noreturn.iter().copied().filter(|e| entry_kinds.contains_key(e)).collect();
    noreturn.sort_unstable();
    let mut noreturn_imports: Vec<usize> = engine.noreturn_imports.iter().copied().collect();
    noreturn_imports.sort_unstable();
    let code_pointers = engine.address_taken.iter().copied().filter(|t| entry_kinds.contains_key(t)).collect();
    let mut jump_tables: Vec<_> = engine.tables.iter().filter(|t| graph.code.contains(&t.site)).cloned().collect();
    jump_tables.sort_by_key(|t| t.site);
    let mut diagnostics = engine.diag.clone();
    diagnostics.passes = passes;
    diagnostics.call_next = graph.code.iter().filter(|at| engine.insns[at].flow == Flow::CallNext).count();
    diagnostics.dangling = graph.dangling(engine);
    for sites in [
        &mut diagnostics.unbounded_tables,
        &mut diagnostics.table_bound_mismatches,
        &mut diagnostics.truncated_tables,
        &mut diagnostics.faulting,
    ] {
        sites.retain(|site| graph.code.contains(site));
        sites.sort_unstable();
        sites.dedup();
    }

    Analysis {
        functions: graph.functions.clone(),
        entry_kinds,
        noreturn,
        noreturn_imports,
        jump_tables,
        calls,
        import_jumps,
        indirect_jumps,
        code_pointers,
        instructions: graph.code.len(),
        coverage,
        unexplained,
        dead_code,
        features,
        diagnostics,
    }
}

fn coverage(engine: &Engine, graph: &Graph) -> (Vec<Coverage>, Vec<Range>, Vec<Range>) {
    let image = engine.image;
    let mut class = vec![UNKNOWN; image.data.len()];
    let mark = |class: &mut Vec<u8>, start: u32, end: u32, value: u8| {
        for byte in &mut class[start as usize..(end as usize).min(image.data.len())] {
            if *byte == UNKNOWN {
                *byte = value;
            }
        }
    };
    for &at in &graph.code {
        mark(&mut class, at, at + engine.insns[&at].len(), CODE);
    }
    for &at in &graph.dead {
        mark(&mut class, at, at + engine.insns[&at].len(), DEAD);
    }
    for (rva, &kind) in engine.kind.iter().enumerate() {
        if kind == TABLE {
            class[rva] = DATA;
        }
    }
    for &at in graph.code.iter().chain(&graph.dead) {
        if let Some((rva, size)) = cfg::absolute_data_refs(engine, &engine.insns[&at])
            && engine.map.contains(rva)
            && size > 0
        {
            mark(&mut class, rva, rva.saturating_add(size), DATA);
        }
    }
    // Unclaimed bytes that something points to, or that hold relocated
    // pointers, are data objects living in the code section (for example the
    // DirectInput data formats linked from dinput8.lib). Each extends to the
    // next run of padding.
    let mut refs: BTreeSet<u32> = engine.address_taken.iter().copied().collect();
    for &slot in &engine.relocs {
        refs.insert(slot);
        if let Ok(value) = engine.image.u32(slot) {
            refs.insert(value.wrapping_sub(image.base));
        }
    }
    for &at in graph.code.iter().chain(&graph.dead) {
        if let Some((rva, _)) = cfg::absolute_data_refs(engine, &engine.insns[&at]) {
            refs.insert(rva);
        }
    }
    for &start in &refs {
        if !engine.map.contains(start) || class[start as usize] != UNKNOWN {
            continue;
        }
        let mut end = start;
        while class.get(end as usize) == Some(&UNKNOWN)
            && engine.map.contains(end)
            && !matches!(image.data.get(end as usize..end as usize + 2), Some([0xcc | 0x90, 0xcc | 0x90]))
        {
            end += 1;
        }
        class[start as usize..end as usize].fill(DATA);
    }

    // NUL-terminated ASCII text (copyright banners and the like).
    for &(start, end) in &engine.map.ranges {
        for run in runs(&class, start, end, UNKNOWN) {
            let mut at = run.start;
            while at < run.end {
                let text_end = (at..run.end).find(|&p| !is_text(image.data[p as usize])).unwrap_or(run.end);
                let terminated = text_end == end || text_end < run.end && image.data[text_end as usize] == 0;
                if text_end - at >= MIN_TEXT && terminated {
                    let mut end = text_end;
                    while end < run.end && image.data[end as usize] == 0 {
                        end += 1;
                    }
                    class[at as usize..end as usize].fill(DATA);
                    at = end;
                } else {
                    at = text_end.max(at + 1);
                }
            }
        }
    }

    let mut sections = Vec::new();
    let mut unexplained = Vec::new();
    let mut dead = Vec::new();
    for section in image.sections.iter().filter(|s| s.is_code()) {
        let Some(&(start, end)) = engine.map.ranges.iter().find(|r| r.0 == section.rva) else { continue };
        let mut at = start;
        while at < end {
            if class[at as usize] != UNKNOWN {
                at += 1;
                continue;
            }
            let bytes = &image.data[at as usize..end as usize];
            let len = match bytes {
                [0, ..] => 1,
                _ => decode::padding_len(bytes).unwrap_or(0) as u32,
            };
            if len > 0 && class[at as usize..(at + len) as usize].iter().all(|&c| c == UNKNOWN) {
                class[at as usize..(at + len) as usize].fill(PADDING);
                at += len;
            } else {
                at += 1;
            }
        }
        let mut cov = Coverage { section: section.name.clone(), start, size: end - start, ..Coverage::default() };
        for rva in start..end {
            match class[rva as usize] {
                CODE => cov.code += 1,
                DATA => cov.data += 1,
                DEAD => cov.dead += 1,
                PADDING => cov.padding += 1,
                _ => cov.unexplained += 1,
            }
        }
        sections.push(cov);
        unexplained.extend(runs(&class, start, end, UNKNOWN));
        dead.extend(runs(&class, start, end, DEAD));
    }
    (sections, unexplained, dead)
}

/// Shortest printable run accepted as a string.
const MIN_TEXT: u32 = 8;

fn is_text(byte: u8) -> bool {
    matches!(byte, 0x20..=0x7e | b'\t' | b'\r' | b'\n')
}

fn runs(class: &[u8], start: u32, end: u32, value: u8) -> Vec<Range> {
    let mut out = Vec::new();
    let mut at = start;
    while at < end {
        if class[at as usize] != value {
            at += 1;
            continue;
        }
        let run_start = at;
        while at < end && class[at as usize] == value {
            at += 1;
        }
        out.push(Range { start: run_start, end: at });
    }
    out
}

fn percent(part: u32, whole: u32) -> f64 {
    if whole == 0 { 100.0 } else { f64::from(part) * 100.0 / f64::from(whole) }
}

/// Human-readable instruction histogram.
pub fn format_features(features: &Features) -> String {
    let mut out = String::new();
    let f = features;
    let _ = writeln!(out, "instruction features over {} distinct instructions:", f.instructions);
    let _ = writeln!(
        out,
        "  x87 {}  MMX {}  SSE {}  SSE2 {}  3DNow! {}  3DNow!+ {}  cmov {}",
        f.x87, f.mmx, f.sse, f.sse2, f.amd_3dnow, f.amd_3dnow_ext, f.cmov
    );
    let _ = writeln!(
        out,
        "  string ops {} (rep-prefixed {})  fs: {}  lock {}  privileged {}",
        f.string_ops, f.rep_string_ops, f.fs_segment, f.lock_prefix, f.privileged
    );
    let notable: Vec<String> = f.notable.iter().map(|(name, n)| format!("{name} {n}")).collect();
    let _ = writeln!(out, "  notable: {}", notable.join(", "));
    let mut mnemonics: Vec<(&String, &u64)> = f.mnemonics.iter().collect();
    mnemonics.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    let _ = writeln!(out, "  mnemonics ({} distinct):", mnemonics.len());
    for chunk in mnemonics.chunks(8) {
        let line: Vec<String> = chunk.iter().map(|(name, n)| format!("{name} {n}")).collect();
        let _ = writeln!(out, "    {}", line.join(", "));
    }
    out
}

/// Human-readable summary of one module's analysis.
pub fn format_summary(image: &Image, analysis: &Analysis, unexplained_limit: usize) -> String {
    let mut out = String::new();
    let blocks: usize = analysis.functions.iter().map(|f| f.blocks.len()).sum();
    let mut kinds: BTreeMap<EntryKind, usize> = BTreeMap::new();
    for kind in analysis.entry_kinds.values() {
        *kinds.entry(*kind).or_default() += 1;
    }
    let _ = writeln!(out, "{} (base {:#x})", image.name, image.base);
    let _ = writeln!(
        out,
        "  functions {}  blocks {}  instructions {}  no-return {}  jump tables {} ({} guarded, {} with index table)",
        analysis.functions.len(),
        blocks,
        analysis.instructions,
        analysis.noreturn.len(),
        analysis.jump_tables.len(),
        analysis.jump_tables.iter().filter(|t| t.guarded).count(),
        analysis.jump_tables.iter().filter(|t| t.index_table.is_some()).count(),
    );
    let kinds: Vec<String> = kinds.iter().map(|(k, n)| format!("{k:?} {n}")).collect();
    let _ = writeln!(out, "  entries by origin: {}", kinds.join(", "));

    let mut direct = 0;
    let mut import = 0;
    let mut thunk = 0;
    let mut register = 0;
    let mut indirect = 0;
    for call in &analysis.calls {
        match call.kind {
            CallKind::Direct(_) => direct += 1,
            CallKind::Import(_) => import += 1,
            CallKind::ImportThunk(_) => thunk += 1,
            CallKind::ImportRegister(_) => register += 1,
            CallKind::Indirect => indirect += 1,
        }
    }
    let _ = writeln!(
        out,
        "  calls: direct {direct}, import {} (via IAT {import}, via thunk {thunk}, via register {register}), indirect {indirect}",
        import + thunk + register
    );
    let _ = writeln!(
        out,
        "  jumps: import {}, unresolved indirect {}",
        analysis.import_jumps.len(),
        analysis.indirect_jumps.len()
    );
    for cov in &analysis.coverage {
        let _ = writeln!(
            out,
            "  {:<8} size {:>8}  code {:>8} ({:.2}%)  data {:>6}  dead {:>5}  padding {:>6} ({:.2}%)  unexplained {:>6}  explained {:.3}% of non-padding",
            cov.section,
            cov.size,
            cov.code,
            percent(cov.code, cov.size),
            cov.data,
            cov.dead,
            cov.padding,
            percent(cov.padding, cov.size),
            cov.unexplained,
            percent(cov.explained(), cov.non_padding()),
        );
    }
    let d = &analysis.diagnostics;
    let _ = writeln!(
        out,
        "  passes {}  rejected candidates {}  misaligned pointers {}  unbounded tables {}  table bound mismatches {}  truncated tables {}  call $+5 {}  faulting {}  dangling {}  decode issues {}",
        d.passes,
        d.rejected_candidates,
        d.misaligned_pointers,
        d.unbounded_tables.len(),
        d.table_bound_mismatches.len(),
        d.truncated_tables.len(),
        d.call_next,
        d.faulting.len(),
        d.dangling.len(),
        d.issues.len()
    );
    for &site in d.dangling.iter().take(unexplained_limit) {
        let _ = writeln!(out, "    dangling successor after {site:#x}");
    }
    for &site in d.unbounded_tables.iter().take(unexplained_limit) {
        let _ = writeln!(out, "    unbounded table at {site:#x}");
    }
    for &site in d.table_bound_mismatches.iter().take(unexplained_limit) {
        let _ = writeln!(out, "    table bound mismatch at {site:#x}");
    }
    for issue in d.issues.iter().take(unexplained_limit) {
        let _ = writeln!(out, "    issue in {:#x} at {:#x}: {}", issue.function, issue.at, issue.reason);
    }
    for issue in d.rejections.iter().take(unexplained_limit) {
        let _ = writeln!(out, "    rejected {:#x} at {:#x}: {}", issue.function, issue.at, issue.reason);
    }
    let total: u32 = analysis.unexplained.iter().map(Range::len).sum();
    let _ = writeln!(out, "  unexplained ranges {} ({} bytes)", analysis.unexplained.len(), total);
    for range in analysis.unexplained.iter().take(unexplained_limit) {
        let len = range.len().min(16) as usize;
        let bytes: Vec<String> =
            image.data[range.start as usize..range.start as usize + len].iter().map(|b| format!("{b:02x}")).collect();
        let _ = writeln!(out, "    {:#08x}..{:#08x} ({:>5} bytes)  {}", range.start, range.end, range.len(), bytes.join(" "));
    }
    out
}
