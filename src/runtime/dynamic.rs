//! Guest code that does not exist until the program runs.
//!
//! Some code is never in a module file: XIII.exe, for one, decrypts and
//! decompresses a code blob hidden in a data file into a heap block,
//! relocates it there and calls into it. When dispatch meets a target that
//! no module contains, [`lift_at`] treats the memory block holding it (the
//! heap block, or else the committed region) as an image of its own,
//! analyzes it from that target and lifts its functions with a JIT of its
//! own, exactly as the ahead-of-time pipeline does for module code. Later
//! misses in the same block lift whatever new functions they reach; if the
//! block's bytes changed in between, the functions lifted from the old
//! bytes are retired first.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use anyhow::{Context as _, Result, anyhow, bail};

use crate::analysis;
use crate::cpu::GuestFn;
use crate::lift::{self, Block, CodeMeta, Function, JitLifter, JitOptions, LiftInput, Resolver};
use crate::mem::MEM_COMMIT;
use crate::pe::Image;

use super::Runtime;
use super::code::FunctionInfo;
use super::dispatch;

/// A memory block code was lifted from.
struct Region {
    size: u32,
    /// Hash of the bytes the functions were lifted from.
    hash: u64,
    entries: Vec<u32>,
}

/// Blocks lifted so far, by start address. The lock also serializes lifting.
pub struct DynamicRegions(Mutex<HashMap<u32, Region>>);

impl DynamicRegions {
    pub fn new() -> DynamicRegions {
        DynamicRegions(Mutex::new(HashMap::new()))
    }
}

/// Largest block lifted at once.
const MAX_REGION: u32 = 16 << 20;

/// Lifts the guest code at `target`, outside every module, and returns its
/// host function. `Err` explains why there is no code to run there.
pub fn lift_at(rt: &Runtime, target: u32) -> Result<GuestFn> {
    let mut regions = rt.dynamic.0.lock().unwrap();
    // Another thread may have lifted it while this one waited.
    if let Some(f) = rt.code.lookup(target) {
        return Ok(f);
    }
    let (base, size) = block_of(rt, target)?;
    let bytes = rt.process.mem.read_bytes(base, size).map_err(|f| anyhow!("reading the code block: {f}"))?;
    let hash = fnv1a(&bytes);
    let mut known: HashSet<u32> = HashSet::new();
    if let Some(region) = regions.get(&base) {
        if region.hash == hash && region.size == size {
            known.extend(&region.entries);
        } else {
            rt.code.retire_dynamic(&region.entries);
            regions.remove(&base);
        }
    }
    let name = format!("code@{base:08x}");
    dump_block(&name, hash, target, &bytes);
    let image = Image::from_memory(&name, base, bytes, target - base);
    let analysis = analysis::analyze(&image).with_context(|| format!("analyzing {name}"))?;
    let entries = lift_functions(rt, &image, &analysis, &known)?;
    if rt.trace.imports {
        super::trace::line(0, format_args!("lifted {} functions of {name} ({size:#x} bytes) at run time", entries.len()));
    }
    let region = regions.entry(base).or_insert(Region { size, hash, entries: Vec::new() });
    region.entries.extend(entries);
    rt.code.lookup(target).ok_or_else(|| anyhow!("{name}: no function was lifted at {target:#010x}"))
}

/// The memory block holding `target`: its heap block, or the committed
/// part of the virtual memory allocation around it.
fn block_of(rt: &Runtime, target: u32) -> Result<(u32, u32)> {
    if rt.process.loader.read().unwrap().module_containing(target).is_some() {
        bail!("inside a module, but no lifted function starts there");
    }
    if let Some(block) = rt.process.heaps.lock().unwrap().block_containing(target) {
        return Ok(block);
    }
    let mem = &rt.process.mem;
    let here = mem.query(target);
    if here.state != MEM_COMMIT {
        bail!("not in committed memory");
    }
    // The committed pages around the target within its allocation: walk
    // the allocation's runs of pages from its base.
    let mut start = here.allocation_base;
    let mut at = here.allocation_base;
    let end = loop {
        let run = mem.query(at);
        let run_end = run.base + run.size;
        if run.state != MEM_COMMIT {
            start = run_end;
        } else if run_end > target {
            break run_end;
        }
        at = run_end;
    };
    let start = start.max(target.saturating_sub(MAX_REGION / 2) & !0xfff);
    let end = end.min(start.saturating_add(MAX_REGION));
    Ok((start, end - start))
}

/// Maps the block's own function entries to direct calls.
struct BlockResolver<'a> {
    entries: &'a HashSet<u32>,
    flag_returning: &'a HashSet<u32>,
    trace_calls: bool,
}

impl Resolver for BlockResolver<'_> {
    fn function_symbol(&self, guest: u32) -> Option<String> {
        (!self.trace_calls && self.entries.contains(&guest)).then(|| lift::guest_symbol(guest))
    }

    fn import_symbol(&self, _slot: u32) -> Option<String> {
        None
    }

    fn returns_flags(&self, entry: u32) -> bool {
        self.flag_returning.contains(&entry)
    }
}

/// A function to lift and the blocks it can resume at.
struct Job {
    function: Function,
    resume: Vec<u32>,
}

fn input<'a>(job: &'a Job, image: &'a Image, switch_tables: &'a HashMap<u32, Vec<u32>>) -> LiftInput<'a> {
    LiftInput {
        function: &job.function,
        code: &image.data,
        code_base: image.base,
        switch_tables,
        resume_points: &job.resume,
    }
}

/// Lifts every function of `analysis` not in `known` into a new JIT,
/// registers them with the runtime's code and returns their entries.
fn lift_functions(rt: &Runtime, image: &Image, analysis: &analysis::Analysis, known: &HashSet<u32>) -> Result<Vec<u32>> {
    let base = image.base;
    let switch_tables: HashMap<u32, Vec<u32>> = analysis
        .jump_tables
        .iter()
        .map(|t| {
            let targets = t.targets.iter().map(|&rva| base + rva);
            let filler = t.targets.first().map(|&rva| base + rva).into_iter().cycle().take(t.first_key as usize);
            (base + t.site, filler.chain(targets).collect())
        })
        .collect();
    let code_pointers: HashSet<u32> = analysis.code_pointers.iter().map(|&p| base + p).collect();
    let jobs: Vec<Job> = analysis
        .functions
        .iter()
        .filter(|f| !known.contains(&(base + f.entry)) && !rt.code.is_static(base + f.entry))
        .map(|f| {
            let entry = base + f.entry;
            let blocks: Vec<Block> = f.blocks.iter().map(|b| Block { start: base + b.start, end: base + b.end }).collect();
            let resume = blocks.iter().map(|b| b.start).filter(|&s| s != entry && code_pointers.contains(&s)).collect();
            Job { function: Function { entry, blocks }, resume }
        })
        .collect();
    let mut flag_returning = HashSet::new();
    for job in &jobs {
        if let Ok(targets) = lift::flag_returning_call_targets(&input(job, image, &switch_tables)) {
            flag_returning.extend(targets);
        }
    }
    let entries: HashSet<u32> = jobs.iter().map(|j| j.function.entry).collect();
    let resolver = BlockResolver { entries: &entries, flag_returning: &flag_returning, trace_calls: rt.trace.calls };
    let helpers = dispatch::symbols();
    let mut jit = JitLifter::with_options(JitOptions { symbols: &helpers, lookup: None, arena: None, verify: false })?;
    let mut lifted = Vec::new();
    for job in &jobs {
        let entry = job.function.entry;
        let name = lift::guest_symbol(entry);
        let (id, size, meta, mut resume) = match jit.lift(&input(job, image, &switch_tables), &resolver, &name) {
            Ok(l) => (l.id, l.code_size, l.meta, job.resume.clone()),
            Err(error) => {
                eprintln!("xiii-recomp: lifting run-time code at {entry:#010x} failed: {error:#}");
                (jit.declare(&name)?, 0, CodeMeta::default(), Vec::new())
            }
        };
        resume.sort_unstable();
        lifted.push((entry, id, size, meta, resume));
    }
    jit.finalize()?;
    let functions: Vec<FunctionInfo> = lifted
        .into_iter()
        .map(|(entry, id, size, meta, resume)| FunctionInfo { entry, host: jit.address(id) as usize, size, meta, resume })
        .collect();
    let entries = functions.iter().map(|f| f.entry).collect();
    if !rt.code.add_dynamic(functions, jit) {
        bail!("too many blocks of run-time code");
    }
    Ok(entries)
}

/// Environment variable naming a directory to save every block lifted at
/// run time into (diagnostic aid: the bytes as they were when lifted).
const DUMP_DIR_VAR: &str = "XIII_RECOMP_DUMP_CODE";

/// Saves the block as `<name>-<hash>.bin` under the dump directory, if one
/// is set, and says where.
fn dump_block(name: &str, hash: u64, target: u32, bytes: &[u8]) {
    let Some(dir) = std::env::var_os(DUMP_DIR_VAR) else { return };
    let path = std::path::Path::new(&dir).join(format!("{name}-{hash:016x}.bin"));
    match std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&path, bytes)) {
        Ok(()) => eprintln!("xiii-recomp: saved {name} (entry {target:#010x}, {:#x} bytes) to {}", bytes.len(), path.display()),
        Err(error) => eprintln!("xiii-recomp: saving {name} to {}: {error}", path.display()),
    }
}

/// 64-bit FNV-1a.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3))
}
