//! Starts the recompiled game: DLL initialization, the executable's entry
//! point and guest threads, each on a host thread of its own.

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex, Weak};

use anyhow::{Context as _, Result, anyhow, bail};

use crate::cpu::{Cpu, ESP, GuestFn};
use crate::import_names::normalize_dll;
use crate::loader::GAME_MODULES;
use crate::win32::guest_call::GuestInvoker;
use crate::win32::table::{HostFn, HostTable};
use crate::win32::trap::fatal;
use crate::win32::{Process, ProcessConfig, thread};

use super::pipeline::{self, Stats};
use super::trace::Trace;
use super::{Runtime, ThreadState, Unwind, Unwinding, begin_unwind, call_guest, call_pushed, fault, thread_state};

const DLL_PROCESS_ATTACH: u32 = 1;
const DLL_THREAD_ATTACH: u32 = 2;
const DLL_THREAD_DETACH: u32 = 3;

/// Host stack of the main guest thread. Lifted frames are larger than the
/// guest frames they run, and the reservation costs nothing until used.
const MAIN_STACK: usize = 1 << 30;
const THREAD_STACK: usize = 256 << 20;

#[derive(Clone, Debug, Default)]
pub struct RunOptions {
    pub trace: Trace,
    pub verify: bool,
    /// Lift threads; 0 for all cores.
    pub threads: usize,
    /// Arguments after the executable on the guest command line.
    pub args: Vec<String>,
    /// Directory the game's writes go to, instead of the game directory.
    pub data_dir: Option<std::path::PathBuf>,
    /// `DLL!Symbol=value[:argument bytes]` overrides for imports the
    /// runtime does not implement (debugging aid, see `FakeImport`).
    pub fakes: Vec<String>,
    /// A disc image, or a directory holding the game's disc images, for the
    /// virtual CD-ROM drive.
    pub cd: Option<std::path::PathBuf>,
    /// Host path to load `XIII.exe` from, in place of the copy in the
    /// game's system directory; everything else still comes from there.
    pub exe: Option<std::path::PathBuf>,
}

/// Volume labels of the discs the game accepts in the drive (Window.dll's
/// `UnWinIsCdAvailable` compares the label with these).
const PLAY_DISCS: [&str; 3] = ["XIII_CD2", "XIII_CD3", "XIII_CD4"];

/// The disc image to put in the drive: `path` itself, or the first play
/// disc among the images found below the directory `path`.
fn play_disc(path: &Path) -> Result<std::path::PathBuf> {
    if path.is_file() {
        return Ok(path.to_path_buf());
    }
    let mut images = Vec::new();
    let mut dirs = vec![path.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
            let p = entry?.path();
            if p.is_dir() {
                dirs.push(p);
            } else if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("bin") || e.eq_ignore_ascii_case("iso")) {
                images.push(p);
            }
        }
    }
    images.sort();
    let mut labelled = Vec::new();
    for image in images {
        if let Ok(disc) = crate::disc::Disc::open(&image) {
            labelled.push((disc.volume.clone(), image));
        }
    }
    for wanted in PLAY_DISCS {
        if let Some((_, image)) = labelled.iter().find(|(label, _)| label.eq_ignore_ascii_case(wanted)) {
            return Ok(image.clone());
        }
    }
    let found: Vec<&str> = labelled.iter().map(|(l, _)| l.as_str()).collect();
    bail!("no play disc ({}) among the images in {} (found {found:?})", PLAY_DISCS.join(", "), path.display())
}

/// Parses `DLL!Symbol=value[:argument bytes]`.
fn parse_fake(spec: &str) -> Result<(String, String, u32, u32)> {
    let bad = || anyhow!("--fake-import {spec}: expected DLL!Symbol=value[:argument bytes]");
    let (name, rest) = spec.split_once('=').ok_or_else(bad)?;
    let (dll, symbol) = name.split_once('!').ok_or_else(bad)?;
    let (value, bytes) = rest.split_once(':').unwrap_or((rest, "0"));
    let number = |s: &str| -> Result<u32> {
        let s = s.trim();
        Ok(match s.strip_prefix("0x") {
            Some(hex) => u32::from_str_radix(hex, 16)?,
            None => s.parse::<i64>()? as u32,
        })
    };
    Ok((dll.to_string(), symbol.to_string(), number(value)?, number(bytes)?))
}

pub fn register(t: &mut HostTable) {
    t.add("kernel32", "ExitThread", HostFn { func: exit_thread as GuestFn, stack_bytes: Some(4) });
}

/// `ExitThread(code)`: abandons every frame of the calling guest thread.
unsafe extern "C" fn exit_thread(cpu: *mut Cpu) {
    // SAFETY: called by guest code through the import ABI.
    let cpu = unsafe { &mut *cpu };
    // SAFETY: CPUs running guest code are attached to their process.
    let process = unsafe { &*cpu.process.cast::<Process>() };
    let code = process.mem.read_u32(cpu.regs[ESP] + 4).unwrap_or(0);
    begin_unwind(cpu, Unwind::Exit { code });
}

/// Loads and recompiles the game in `game_dir` and installs the runtime's
/// hooks in its process; [`run_main`] then runs it.
pub fn prepare(game_dir: &Path, options: &RunOptions) -> Result<Arc<Runtime>> {
    let mut config = ProcessConfig::new(game_dir);
    config.args = options.args.clone();
    if let Some(exe) = &options.exe {
        anyhow::ensure!(exe.is_file(), "executable {} is not a file", exe.display());
        config.exe_override = Some(exe.clone());
    }
    if let Some(dir) = &options.data_dir {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        config.data_dir = Some(dir.clone());
        config.registry_file = Some(dir.join("registry.json"));
    }
    if let Some(cd) = &options.cd {
        let image = play_disc(cd)?;
        println!("xiii-recomp: drive D: holds {}", image.display());
        config.cd_image = Some(image);
    }
    let process = Process::new(config)?;
    process.load_modules(GAME_MODULES)?;
    let (runtime, stats) = build(&process, options)?;
    println!("{}", stats.summary());
    let runtime = Arc::new(runtime);
    start(&runtime);
    Ok(runtime)
}

/// Runs DLL initialization and the executable's entry point on a new host
/// thread and waits for it. Returns the exit code when the main thread
/// ends without `ExitProcess`.
pub fn run_main(runtime: &Arc<Runtime>) -> Result<i32> {
    let main = runtime.clone();
    let handle = std::thread::Builder::new()
        .name("guest-main".into())
        .stack_size(MAIN_STACK)
        .spawn(move || main_thread(main))
        .context("starting the main guest thread")?;
    handle.join().map_err(|_| anyhow!("the main guest thread panicked"))?
}

/// Lifts the program loaded in `process`.
pub fn build(process: &Arc<Process>, options: &RunOptions) -> Result<(Runtime, Stats)> {
    let mut fakes = std::collections::HashMap::new();
    for spec in &options.fakes {
        let (dll, symbol, value, arg_bytes) = parse_fake(spec)?;
        let stub = process
            .resolve_import(&dll, &symbol)
            .filter(|&a| process.loader.read().unwrap().stub_at(a).is_some())
            .ok_or_else(|| anyhow!("--fake-import {spec}: {dll}!{symbol} is not a system DLL import"))?;
        let name = format!("{}!{symbol}", dll.to_ascii_uppercase());
        fakes.insert(stub, super::FakeImport { name, value, arg_bytes, calls: Default::default() });
    }
    let pipeline_options = pipeline::Options {
        trace: options.trace,
        verify: options.verify,
        threads: options.threads,
        dispatched_stubs: fakes.keys().copied().collect(),
    };
    let (code, stats) = pipeline::build(process, &pipeline_options)?;
    let runtime = Runtime {
        process: process.clone(),
        code,
        trace: options.trace,
        initialized: Mutex::new(Vec::new()),
        fakes,
        log: super::LogHook::new(process),
        dynamic: super::dynamic::DynamicRegions::new(),
    };
    Ok((runtime, stats))
}

/// Runs guest function pointers that host imports call (window and dialog
/// procedures, timer callbacks) as recompiled code.
struct Invoker {
    runtime: Weak<Runtime>,
}

const _: () = assert!(crate::win32::guest_call::HOST_RETURN_ADDRESS == super::HOST_RETURN);

impl GuestInvoker for Invoker {
    fn invoke(&self, cpu: &mut Cpu, addr: u32) {
        if !cpu.thread.is_null() {
            // SAFETY: the CPU runs guest code on this thread. A non-local
            // transfer leaves the CPU to the transfer: the import that made
            // the call sees it through `is_unwinding` and returns at once.
            let _ = unsafe { call_pushed(cpu, addr) };
            return;
        }
        // A host thread that is not a guest thread of the runtime (the
        // multimedia timer thread) calls guest code: give it a thread state
        // for the duration of the call.
        let Some(runtime) = self.runtime.upgrade() else { return };
        with_thread(&runtime, cpu, |cpu| {
            // SAFETY: `with_thread` set the CPU up for this thread.
            let result = unsafe { call_pushed(cpu, addr) };
            if result.is_err() {
                let code = exit_code(cpu, Err(Unwinding));
                fatal(format_args!("guest callback {addr:#010x} ended its host thread (code {code:#x})"));
            }
        });
    }
}

/// Installs fault handling, the thread starter, the DLL initializer and the
/// guest invoker.
pub fn start(runtime: &Arc<Runtime>) {
    fault::install();
    let weak: Weak<Runtime> = Arc::downgrade(runtime);
    runtime.process.set_guest_invoker(Arc::new(Invoker { runtime: weak.clone() }));
    let starter = weak.clone();
    runtime.process.set_thread_starter(Box::new(move |_process, cpu, entry| {
        let Some(runtime) = starter.upgrade() else { return };
        let parked = thread::ParkedCpu(cpu);
        let spawned = std::thread::Builder::new().name("guest".into()).stack_size(THREAD_STACK).spawn(move || {
            let parked = parked;
            guest_thread(runtime, parked.0, entry)
        });
        if let Err(error) = spawned {
            fatal(format_args!("cannot start a guest thread: {error}"));
        }
    }));
    // `LoadLibrary` of a DLL first initializes the game DLLs it imports,
    // as the Windows loader does; until then their C runtime (heap, TLS)
    // is not set up.
    runtime.process.set_module_initializer(Box::new(move |cpu, base| {
        if let Some(runtime) = weak.upgrade() {
            for module in init_order_from(&runtime.process, base) {
                initialize(&runtime, cpu, module);
            }
        }
    }));
}

/// Runs a DLL's entry point for `DLL_PROCESS_ATTACH`, once. False when it
/// returned FALSE.
fn initialize(runtime: &Runtime, cpu: &mut Cpu, base: u32) -> bool {
    let entry = {
        let loader = runtime.process.loader.read().unwrap();
        match loader.module_by_base(base) {
            Some(m) if m.is_dll && !m.host && m.entry != 0 => m.entry,
            _ => return true,
        }
    };
    {
        let mut done = runtime.initialized.lock().unwrap();
        if done.contains(&base) {
            return true;
        }
        done.push(base);
    }
    // SAFETY: the CPU runs guest code on this thread.
    match unsafe { call_guest(cpu, entry, &[base, DLL_PROCESS_ATTACH, 1]) } {
        Ok(ok) => ok != 0,
        Err(Unwinding) => true,
    }
}

/// Game DLLs the executable loads statically, dependencies first.
fn static_init_order(process: &Process) -> Vec<u32> {
    let exe = process.loader.read().unwrap().exe().map(|m| m.base);
    exe.map_or_else(Vec::new, |base| init_order_from(process, base))
}

/// The game DLL at `root` and every game DLL it imports, directly or
/// not, dependencies first: what Windows initializes when it loads `root`.
pub fn init_order_from(process: &Process, root: u32) -> Vec<u32> {
    let loader = process.loader.read().unwrap();
    let Some(root) = loader.module_by_base(root) else { return Vec::new() };
    let mut reachable = HashSet::new();
    let mut work = vec![root.name.clone()];
    while let Some(name) = work.pop() {
        let Some(m) = loader.module_by_name(&name) else { continue };
        if m.host || !reachable.insert(normalize_dll(&m.name)) {
            continue;
        }
        if let Some(image) = &m.image {
            work.extend(image.imports.iter().map(|i| i.dll.clone()));
        }
    }
    loader
        .init_order()
        .into_iter()
        .filter(|&base| loader.module_by_base(base).is_some_and(|m| reachable.contains(&normalize_dll(&m.name))))
        .collect()
}

/// Runs guest code on this host thread with `cpu`.
pub fn with_thread<R>(runtime: &Arc<Runtime>, cpu: &mut Cpu, body: impl FnOnce(&mut Cpu) -> R) -> R {
    let id = thread::teb_thread_id(&runtime.process.mem, cpu.fs_base);
    let mut state = ThreadState::new(runtime.clone(), id);
    cpu.thread = (&mut *state as *mut ThreadState).cast();
    fault::enter_thread(cpu);
    let result = body(cpu);
    fault::leave_thread();
    cpu.thread = std::ptr::null_mut();
    result
}

/// The exit code of a thread's top-level guest call.
fn exit_code(cpu: &mut Cpu, result: Result<u32, Unwinding>) -> u32 {
    match result {
        Ok(code) => code,
        // SAFETY: the CPU belongs to this thread.
        Err(Unwinding) => match unsafe { thread_state(cpu) }.and_then(|t| t.unwind.take()) {
            Some(Unwind::Exit { code }) => code,
            other => fatal(format_args!("guest thread ended in an unfinished non-local transfer {other:x?}")),
        },
    }
}

fn main_thread(runtime: Arc<Runtime>) -> Result<i32> {
    let process = runtime.process.clone();
    let mut cpu = process.main_thread()?;
    let order = static_init_order(&process);
    let entry = process.loader.read().unwrap().exe().map(|m| m.entry).ok_or_else(|| anyhow!("no executable loaded"))?;
    let id = thread::teb_thread_id(&process.mem, cpu.fs_base);
    let code = with_thread(&runtime, &mut cpu, |cpu| -> Result<u32> {
        for base in order {
            if !initialize(&runtime, cpu, base) {
                let name = process.loader.read().unwrap().module_by_base(base).map(|m| m.name.clone());
                bail!("{} failed to initialize (DllMain returned FALSE)", name.unwrap_or_default());
            }
        }
        // SAFETY: the CPU runs guest code on this thread.
        let result = unsafe { call_guest(cpu, entry, &[]) };
        Ok(exit_code(cpu, result))
    })?;
    process.thread_exited(id, code);
    Ok(code as i32)
}

fn guest_thread(runtime: Arc<Runtime>, mut cpu: Box<Cpu>, entry: u32) {
    let id = thread::teb_thread_id(&runtime.process.mem, cpu.fs_base);
    // `new_thread` left a zero return address and the parameter on the
    // stack, as `CreateThread` does; call the entry like any guest function.
    let parameter = runtime.process.mem.read_u32(cpu.regs[ESP] + 4).unwrap_or(0);
    cpu.regs[ESP] += 8;
    let code = with_thread(&runtime, &mut cpu, |cpu| {
        notify_threads(&runtime, cpu, DLL_THREAD_ATTACH);
        // SAFETY: the CPU runs guest code on this thread.
        let result = unsafe { call_guest(cpu, entry, &[parameter]) };
        let code = exit_code(cpu, result);
        notify_threads(&runtime, cpu, DLL_THREAD_DETACH);
        code
    });
    runtime.process.thread_exited(id, code);
}

/// `DllMain(DLL_THREAD_ATTACH/DETACH)` for every initialized DLL that did
/// not opt out.
fn notify_threads(runtime: &Runtime, cpu: &mut Cpu, reason: u32) {
    let modules = runtime.initialized.lock().unwrap().clone();
    let skip = runtime.process.no_thread_calls.lock().unwrap().clone();
    for base in modules {
        if skip.contains(&base) {
            continue;
        }
        let entry = runtime.process.loader.read().unwrap().module_by_base(base).map_or(0, |m| m.entry);
        if entry != 0 {
            // SAFETY: the CPU runs guest code on this thread.
            if unsafe { call_guest(cpu, entry, &[base, reason, 0]) }.is_err() {
                let _ = exit_code(cpu, Err(Unwinding));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// WinDrv.dll is loaded at run time by the engine; Bink's DLL, which
    /// only WinDrv imports, has to be initialized with it.
    #[test]
    fn loading_a_dll_initializes_the_dlls_it_imports_first() {
        let Some(dir) = std::env::var_os("XIII_GAME_DIR") else {
            eprintln!("XIII_GAME_DIR not set, skipping");
            return;
        };
        let process = Process::new(ProcessConfig::new(Path::new(&dir))).unwrap();
        process.load_modules(GAME_MODULES).unwrap();
        let base = |name: &str| process.loader.read().unwrap().module_by_name(name).unwrap().base;
        let at_start = static_init_order(&process);
        assert!(!at_start.contains(&base("binkw32.dll")), "XIII.exe does not import Bink");
        let order = init_order_from(&process, base("WinDrv.dll"));
        let pos = |name: &str| order.iter().position(|&b| b == base(name));
        assert_eq!(order.last(), Some(&base("WinDrv.dll")));
        assert!(pos("binkw32.dll").unwrap() < pos("WinDrv.dll").unwrap());
        assert!(pos("Core.dll").unwrap() < pos("Engine.dll").unwrap());
    }
}
