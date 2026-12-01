//! Recompiles every loaded game module: analysis, then lifting of every
//! function in parallel JIT shards, then linking.
//!
//! Each worker thread owns one JIT and takes functions from a shared queue,
//! biggest first. Calls between functions of the same shard are direct;
//! calls into other shards and to host imports go through symbols that are
//! resolved when all shards have placed their code.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow};

use crate::analysis::{self, Analysis};
use crate::lift::{self, Block, CodeMeta, Function, JitLifter, JitOptions, LiftInput, LiftReport, Resolver};
use crate::pe::Image;
use crate::win32::Process;

use super::code::{Code, FunctionInfo};
use super::dispatch;
use super::trace::Trace;

#[derive(Clone, Debug, Default)]
pub struct Options {
    pub trace: Trace,
    /// Run Cranelift's verifier on every function.
    pub verify: bool,
    /// Worker threads; 0 uses every available core.
    pub threads: usize,
    /// Import stubs that calls must reach through dispatch rather than
    /// directly (the runtime overrides them).
    pub dispatched_stubs: HashSet<u32>,
}

/// What the pipeline did.
#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub modules: usize,
    pub functions: usize,
    /// Functions containing instructions lifted as traps.
    pub with_traps: usize,
    /// Functions whose translation failed (they trap on entry).
    pub failed: usize,
    pub guest_instructions: usize,
    pub host_bytes: u64,
    pub analysis: Duration,
    pub prepare: Duration,
    pub lift: Duration,
    pub link: Duration,
    pub threads: usize,
    /// Mnemonics lifted as traps, with how often.
    pub trapped: Vec<(String, usize)>,
    /// Errors of failed functions (first few).
    pub errors: Vec<String>,
}

impl Stats {
    pub fn summary(&self) -> String {
        let mut out = format!(
            "recompiled {} modules: {} functions ({} with trapped instructions, {} failed), {} guest instructions -> {:.1} MiB of host code\n  analysis {:.2}s, preparation {:.2}s, lifting {:.2}s on {} threads, linking {:.2}s",
            self.modules,
            self.functions,
            self.with_traps,
            self.failed,
            self.guest_instructions,
            self.host_bytes as f64 / (1024.0 * 1024.0),
            self.analysis.as_secs_f64(),
            self.prepare.as_secs_f64(),
            self.lift.as_secs_f64(),
            self.threads,
            self.link.as_secs_f64(),
        );
        if !self.trapped.is_empty() {
            let list: Vec<String> = self.trapped.iter().map(|(m, n)| format!("{m} x{n}")).collect();
            out.push_str(&format!("\n  trapped instructions: {}", list.join(", ")));
        }
        for error in &self.errors {
            out.push_str(&format!("\n  failed: {error}"));
        }
        out
    }
}

/// One game module as the pipeline sees it.
struct ModuleCode {
    name: String,
    base: u32,
    image: Arc<Image>,
    /// The mapped (relocated and bound) image.
    bytes: Vec<u8>,
    analysis: Analysis,
    switch_tables: HashMap<u32, Vec<u32>>,
    code_pointers: HashSet<u32>,
}

/// A guest function to lift, in guest addresses.
struct Job {
    module: usize,
    function: Function,
    resume: Vec<u32>,
    weight: u32,
}

/// Maps guest addresses to the symbols of the whole program.
struct ProgramResolver<'a> {
    entries: &'a HashSet<u32>,
    imports: &'a HashMap<u32, String>,
    flag_returning: &'a HashSet<u32>,
    trace: Trace,
}

impl Resolver for ProgramResolver<'_> {
    fn function_symbol(&self, guest: u32) -> Option<String> {
        (!self.trace.calls && self.entries.contains(&guest)).then(|| lift::guest_symbol(guest))
    }

    fn import_symbol(&self, slot: u32) -> Option<String> {
        let symbol = self.imports.get(&slot)?;
        let traced = if symbol.starts_with(HOST_PREFIX) { self.trace.imports } else { self.trace.calls };
        (!traced).then(|| symbol.clone())
    }

    fn returns_flags(&self, entry: u32) -> bool {
        self.flag_returning.contains(&entry)
    }
}

const HOST_PREFIX: &str = "host_";

fn host_symbol(stub: u32) -> String {
    format!("{HOST_PREFIX}{stub:08x}")
}

/// Code reserved per shard: direct calls inside a shard must stay within
/// the ±128 MiB reach of an arm64 `bl`.
const SHARD_ARENA: usize = 128 << 20;

/// Analyzes and lifts every game module loaded in `process`.
pub fn build(process: &Arc<Process>, options: &Options) -> Result<(Code, Stats)> {
    let mut stats = Stats::default();
    let started = Instant::now();
    let mut modules = analyze_modules(process)?;
    stats.modules = modules.len();
    stats.analysis = started.elapsed();

    let started = Instant::now();
    let entries: HashSet<u32> = modules
        .iter()
        .flat_map(|m| m.analysis.functions.iter().map(move |f| m.base + f.entry))
        .collect();
    let imports = import_symbols(process, &modules, &entries, &options.dispatched_stubs);
    for m in &mut modules {
        m.switch_tables = switch_tables(m);
        m.code_pointers = m.analysis.code_pointers.iter().map(|&p| m.base + p).collect();
    }
    let mut jobs = make_jobs(&modules);
    jobs.sort_by_key(|j| std::cmp::Reverse(j.weight));
    let threads = if options.threads == 0 {
        std::thread::available_parallelism().map_or(4, |n| n.get())
    } else {
        options.threads
    };
    stats.threads = threads;
    let flag_returning = flag_returning_targets(&modules, &jobs, threads);
    stats.prepare = started.elapsed();

    let started = Instant::now();
    let resolver = ProgramResolver { entries: &entries, imports: &imports, flag_returning: &flag_returning, trace: options.trace };
    let symbols: Arc<OnceLock<HashMap<String, usize>>> = Arc::new(OnceLock::new());
    let stubs = Arc::new(host_stub_symbols(process));
    let next = AtomicUsize::new(0);
    let shards: Vec<Result<(JitLifter, Vec<ShardResult>)>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                let symbols = symbols.clone();
                let stubs = stubs.clone();
                let (modules, jobs, resolver, next) = (&modules, &jobs, &resolver, &next);
                std::thread::Builder::new()
                    .stack_size(64 << 20)
                    .spawn_scoped(scope, move || lift_shard(modules, jobs, resolver, next, symbols, stubs, options.verify))
                    .expect("spawning a lift thread")
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap_or_else(|_| Err(anyhow!("a lift thread panicked")))).collect()
    });
    let mut jits = Vec::new();
    let mut results = Vec::new();
    for shard in shards {
        let (jit, shard_results) = shard?;
        results.push(shard_results);
        jits.push(jit);
    }
    stats.lift = started.elapsed();

    let started = Instant::now();
    let mut addresses = HashMap::new();
    for (jit, shard_results) in jits.iter().zip(&results) {
        for r in shard_results {
            addresses.insert(lift::guest_symbol(r.entry), jit.address(r.id) as usize);
        }
    }
    symbols.set(addresses).map_err(|_| anyhow!("symbols set twice"))?;
    let finalized: Vec<Result<()>> = std::thread::scope(|scope| {
        let handles: Vec<_> = jits.iter_mut().map(|jit| scope.spawn(move || jit.finalize())).collect();
        handles.into_iter().map(|h| h.join().unwrap_or_else(|_| Err(anyhow!("linking panicked")))).collect()
    });
    for f in finalized {
        f?;
    }

    let mut functions = Vec::new();
    let mut trapped: HashMap<String, usize> = HashMap::new();
    for (jit, shard_results) in jits.iter().zip(results) {
        for r in shard_results {
            stats.functions += 1;
            stats.host_bytes += u64::from(r.code_size);
            stats.guest_instructions += r.report.instructions;
            if let Some(error) = r.error {
                stats.failed += 1;
                if stats.errors.len() < 10 {
                    stats.errors.push(error);
                }
            } else if !r.report.is_clean() {
                stats.with_traps += 1;
            }
            for (_, mnemonic) in &r.report.unimplemented {
                *trapped.entry(mnemonic.clone()).or_default() += 1;
            }
            if !r.report.invalid.is_empty() {
                *trapped.entry("(invalid)".into()).or_default() += r.report.invalid.len();
            }
            functions.push(FunctionInfo {
                entry: r.entry,
                host: jit.address(r.id) as usize,
                size: r.code_size,
                meta: r.meta,
                resume: r.resume,
            });
        }
    }
    let mut trapped: Vec<(String, usize)> = trapped.into_iter().collect();
    trapped.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    stats.trapped = trapped;
    let code = Code::new(functions, jits);
    stats.link = started.elapsed();
    Ok((code, stats))
}

fn analyze_modules(process: &Process) -> Result<Vec<ModuleCode>> {
    let loaded: Vec<(String, u32, u32, Arc<Image>)> = {
        let loader = process.loader.read().unwrap();
        loader
            .modules()
            .iter()
            .filter(|m| !m.host)
            .filter_map(|m| m.image.clone().map(|image| (m.name.clone(), m.base, m.size, image)))
            .collect()
    };
    let analyses: Vec<Result<Analysis>> = std::thread::scope(|scope| {
        let handles: Vec<_> = loaded
            .iter()
            .map(|(_, _, _, image)| {
                std::thread::Builder::new()
                    .stack_size(64 << 20)
                    .spawn_scoped(scope, move || analysis::analyze(image))
                    .expect("spawning an analysis thread")
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap_or_else(|_| Err(anyhow!("analysis panicked")))).collect()
    });
    loaded
        .into_iter()
        .zip(analyses)
        .map(|((name, base, size, image), analysis)| {
            let analysis = analysis.with_context(|| format!("analyzing {name}"))?;
            let bytes = process.mem.read_bytes(base, size).map_err(|f| anyhow!("{name}: reading the mapped image: {f}"))?;
            Ok(ModuleCode {
                name,
                base,
                image,
                bytes,
                analysis,
                switch_tables: HashMap::new(),
                code_pointers: HashSet::new(),
            })
        })
        .collect()
}

/// Symbols for the import address table slots of every module: the host
/// stub or the lifted guest function each slot was bound to.
fn import_symbols(
    process: &Process,
    modules: &[ModuleCode],
    entries: &HashSet<u32>,
    dispatched: &HashSet<u32>,
) -> HashMap<u32, String> {
    let loader = process.loader.read().unwrap();
    let mut out = HashMap::new();
    for m in modules {
        for import in &m.image.imports {
            let slot = m.base + import.iat_rva;
            let Ok(target) = process.mem.read_u32(slot) else { continue };
            if dispatched.contains(&target) {
                continue;
            }
            if loader.stub_at(target).is_some() {
                out.insert(slot, host_symbol(target));
            } else if entries.contains(&target) {
                out.insert(slot, lift::guest_symbol(target));
            }
        }
    }
    out
}

/// Host functions of every import stub bound so far, by symbol.
fn host_stub_symbols(process: &Process) -> HashMap<String, usize> {
    let loader = process.loader.read().unwrap();
    let mut out = HashMap::new();
    for (i, stub) in loader.stubs().iter().enumerate() {
        let addr = crate::loader::STUBS_BASE + i as u32 * crate::loader::STUB_SIZE;
        out.insert(host_symbol(addr), stub.func as usize);
    }
    out
}

/// Switch tables of a module for the lifter: jump site to the targets of
/// keys `0..`, in guest addresses.
fn switch_tables(m: &ModuleCode) -> HashMap<u32, Vec<u32>> {
    m.analysis
        .jump_tables
        .iter()
        .map(|t| {
            let targets = t.targets.iter().map(|&rva| m.base + rva);
            // Keys below `first_key` never reach the jump; give them a valid
            // target so that the table can be indexed by the raw key.
            let filler = t.targets.first().map(|&rva| m.base + rva).into_iter().cycle().take(t.first_key as usize);
            (m.base + t.site, filler.chain(targets).collect())
        })
        .collect()
}

fn make_jobs(modules: &[ModuleCode]) -> Vec<Job> {
    let mut jobs = Vec::new();
    for (index, m) in modules.iter().enumerate() {
        for f in &m.analysis.functions {
            let entry = m.base + f.entry;
            let blocks: Vec<Block> =
                f.blocks.iter().map(|b| Block { start: m.base + b.start, end: m.base + b.end }).collect();
            let resume: Vec<u32> = blocks
                .iter()
                .map(|b| b.start)
                .filter(|&start| start != entry && m.code_pointers.contains(&start))
                .collect();
            let weight = f.blocks.iter().map(|b| b.end - b.start).sum();
            jobs.push(Job { module: index, function: Function { entry, blocks }, resume, weight });
        }
    }
    jobs
}

fn input<'a>(m: &'a ModuleCode, job: &'a Job) -> LiftInput<'a> {
    LiftInput {
        function: &job.function,
        code: &m.bytes,
        code_base: m.base,
        switch_tables: &m.switch_tables,
        resume_points: &job.resume,
    }
}

/// Entries of functions whose callers read flags they return.
fn flag_returning_targets(modules: &[ModuleCode], jobs: &[Job], threads: usize) -> HashSet<u32> {
    let next = AtomicUsize::new(0);
    let found = Mutex::new(HashSet::new());
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                let mut local = Vec::new();
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(job) = jobs.get(i) else { break };
                    if let Ok(targets) = lift::flag_returning_call_targets(&input(&modules[job.module], job)) {
                        local.extend(targets);
                    }
                }
                found.lock().unwrap().extend(local);
            });
        }
    });
    found.into_inner().unwrap()
}

struct ShardResult {
    entry: u32,
    id: cranelift_module::FuncId,
    code_size: u32,
    meta: CodeMeta,
    report: LiftReport,
    resume: Vec<u32>,
    error: Option<String>,
}

fn lift_shard(
    modules: &[ModuleCode],
    jobs: &[Job],
    resolver: &ProgramResolver,
    next: &AtomicUsize,
    symbols: Arc<OnceLock<HashMap<String, usize>>>,
    stubs: Arc<HashMap<String, usize>>,
    verify: bool,
) -> Result<(JitLifter, Vec<ShardResult>)> {
    let lookup = move |name: &str| -> Option<*const u8> {
        let found = if name.starts_with(HOST_PREFIX) { stubs.get(name) } else { symbols.get()?.get(name) };
        found.map(|&p| p as *const u8)
    };
    let helpers = dispatch::symbols();
    let mut jit = JitLifter::with_options(JitOptions {
        symbols: &helpers,
        lookup: Some(Box::new(lookup)),
        arena: Some(SHARD_ARENA),
        verify,
    })?;
    let mut results = Vec::new();
    loop {
        let i = next.fetch_add(1, Ordering::Relaxed);
        let Some(job) = jobs.get(i) else { break };
        let m = &modules[job.module];
        let name = lift::guest_symbol(job.function.entry);
        let input = input(m, job);
        let result = match jit.lift(&input, resolver, &name) {
            Ok(lifted) => ShardResult {
                entry: job.function.entry,
                id: lifted.id,
                code_size: lifted.code_size,
                meta: lifted.meta,
                report: lifted.report,
                resume: job.resume.clone(),
                error: None,
            },
            Err(error) => {
                let id = jit.declare(&name)?;
                ShardResult {
                    entry: job.function.entry,
                    id,
                    code_size: 0,
                    meta: CodeMeta::default(),
                    report: LiftReport::default(),
                    resume: Vec::new(),
                    error: Some(format!("{}+{:#x}: {error:#}", m.name, job.function.entry - m.base)),
                }
            }
        };
        results.push(result);
    }
    Ok((jit, results))
}
