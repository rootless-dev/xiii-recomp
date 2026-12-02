//! Host stand-in for the Windows system DLLs.
//!
//! `Process` holds everything a Windows process has besides its code: the
//! guest address space, loaded modules, heaps, handles, file system view,
//! registry, environment and threads. Host imports reach it through
//! `Cpu::process`.
//!
//! Each system DLL lives in its own file with a `register` function that
//! adds its exports to the `HostTable`; adding a DLL (USER32, GDI32, D3D8,
//! DSOUND, ...) means adding a file and one line in `register_all`.

#![allow(dead_code)]

pub mod abi;
pub mod com;
pub mod fs;
pub mod handles;
pub mod heap;
pub mod regstore;
pub mod table;
pub mod text;
pub mod thread;
pub mod trap;

pub mod dinput8;
pub mod gdi32;
pub mod guest_call;
pub mod ui;
pub mod user32;

mod advapi32;
mod kernel32;
mod mmtimer;
mod ole32;
mod shell;
mod shlwapi;
mod winmm;
pub mod winsock;

pub mod dsound;
pub mod sound;
mod waveout;

#[cfg(test)]
pub mod testing;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock, Weak};
use std::time::Instant;

use anyhow::{Context, Result, anyhow};

use crate::cpu::{Cpu, ESP, GuestFn};
use crate::loader::Loader;
use crate::mem::GuestMemory;
use crate::pe::ImportSymbol;
use handles::{HandleTable, Object, StdStream, WaitKind, WaitState, Waitable};
use heap::{Heap, Heaps};
use table::HostTable;
use thread::{ThreadRecord, ThreadState, Threads, TlsSlots};

/// Every host import the runtime implements.
pub fn host_table() -> &'static HostTable {
    static TABLE: OnceLock<HostTable> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table = HostTable::default();
        register_all(&mut table);
        table
    })
}

fn register_all(table: &mut HostTable) {
    kernel32::register(table);
    crate::runtime::seh::register(table);
    crate::runtime::runner::register(table);
    advapi32::register(table);
    winmm::register(table);
    waveout::register(table);
    dsound::register(table);
    shlwapi::register(table);
    ole32::register(table);
    com::register(table);
    crate::d3d8::register(table);
    user32::register(table);
    gdi32::register(table);
    dinput8::register(table);
    shell::register(table);
    mmtimer::register(table);
    winsock::register(table);
}

/// How the guest process is set up.
#[derive(Clone, Debug)]
pub struct ProcessConfig {
    /// Host directory holding the installed game (`System`, `Maps`, ...).
    pub game_dir: PathBuf,
    /// Windows path the game directory appears at.
    pub guest_root: String,
    /// Directory of the executable, relative to the game directory.
    pub system_dir: String,
    pub exe_name: String,
    /// Host path to load the executable from, in place of the file named
    /// `exe_name` in the system directory. The module keeps `exe_name` as
    /// its name and guest path, so only the file bytes differ.
    pub exe_override: Option<PathBuf>,
    /// Arguments after the executable path on the command line.
    pub args: Vec<String>,
    /// File the registry is loaded from and saved to.
    pub registry_file: Option<PathBuf>,
    /// Directory that receives the game's file writes, so that the game
    /// directory stays untouched (see `fs::FileSystem`).
    pub data_dir: Option<PathBuf>,
    /// Raw image of the disc in the virtual CD-ROM drive `D:`; without one
    /// the machine has no CD-ROM drive.
    pub cd_image: Option<PathBuf>,
    pub env: Vec<(String, String)>,
}

impl ProcessConfig {
    pub fn new(game_dir: impl Into<PathBuf>) -> Self {
        let guest_root = "C:\\XIII".to_string();
        let env = [
            ("ALLUSERSPROFILE", "C:\\Documents and Settings\\All Users"),
            ("COMPUTERNAME", "XIII"),
            ("NUMBER_OF_PROCESSORS", "1"),
            ("OS", "Windows_NT"),
            ("PATH", "C:\\XIII\\System;C:\\WINDOWS\\system32;C:\\WINDOWS"),
            ("PROCESSOR_ARCHITECTURE", "x86"),
            ("SystemDrive", "C:"),
            ("SystemRoot", "C:\\WINDOWS"),
            ("TEMP", "C:\\XIII\\Temp"),
            ("TMP", "C:\\XIII\\Temp"),
            ("USERNAME", "Player"),
            ("USERPROFILE", "C:\\Documents and Settings\\Player"),
            ("windir", "C:\\WINDOWS"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        ProcessConfig {
            game_dir: game_dir.into(),
            guest_root,
            system_dir: "System".into(),
            exe_name: "XIII.exe".into(),
            exe_override: None,
            args: Vec::new(),
            registry_file: None,
            data_dir: None,
            cd_image: None,
            env,
        }
    }

    pub fn guest_system_dir(&self) -> String {
        format!("{}\\{}", self.guest_root.trim_end_matches('\\'), self.system_dir)
    }

    pub fn exe_path(&self) -> String {
        format!("{}\\{}", self.guest_system_dir(), self.exe_name)
    }

    pub fn command_line(&self) -> String {
        let mut line = format!("\"{}\"", self.exe_path());
        for arg in &self.args {
            line.push(' ');
            if arg.contains(' ') {
                line.push_str(&format!("\"{arg}\""));
            } else {
                line.push_str(arg);
            }
        }
        line
    }
}

/// Starts a guest thread: receives the thread's CPU (stack holds the
/// return sentinel and the parameter) and the guest entry address.
pub type ThreadStarter = Box<dyn Fn(Arc<Process>, Box<Cpu>, u32) + Send + Sync>;

/// Runs a game DLL's entry point the first time `LoadLibrary` returns it:
/// receives the calling thread's CPU and the module base.
pub type ModuleInitializer = Box<dyn Fn(&mut Cpu, u32) + Send + Sync>;

/// A CD-ROM drive holding a disc image.
pub struct CdDrive {
    /// Drive letter, upper case.
    pub letter: char,
    pub disc: crate::disc::Disc,
}

impl CdDrive {
    /// Whether a root path such as `D:\` or `d:` names this drive.
    pub fn is_root(&self, root: &str) -> bool {
        let mut chars = root.chars();
        chars.next().is_some_and(|c| c.eq_ignore_ascii_case(&self.letter))
            && chars.next() == Some(':')
            && matches!(chars.as_str(), "" | "\\" | "/")
    }
}

/// Named synchronization objects and the lock that guards every wait.
#[derive(Default)]
pub struct SyncNames {
    pub named: HashMap<String, Arc<Waitable>>,
}

pub struct Process {
    pub mem: GuestMemory,
    pub loader: RwLock<Loader>,
    pub config: ProcessConfig,
    pub heaps: Mutex<Heaps>,
    pub process_heap: u32,
    pub handles: Mutex<HandleTable>,
    pub std_handles: Mutex<[u32; 3]>,
    pub fs: Mutex<fs::FileSystem>,
    pub registry: Mutex<regstore::RegistryStore>,
    pub env: Mutex<Vec<(String, String)>>,
    pub tls: Mutex<TlsSlots>,
    pub threads: Mutex<Threads>,
    /// Running threads with a nonzero suspend count. They stop at their
    /// next host call (see `stop_if_suspended`).
    suspend_requests: AtomicU32,
    /// Paired with `threads`; notified when a suspend count drops to zero.
    resume_cv: Condvar,
    /// Lock held while inspecting or changing any waitable state and any
    /// critical section; `sync_cv` is notified after every change.
    pub sync: Mutex<SyncNames>,
    pub sync_cv: Condvar,
    pub peb: u32,
    pub command_line_a: u32,
    pub command_line_w: u32,
    pub start: Instant,
    pub unhandled_filter: AtomicU32,
    pub error_mode: AtomicU32,
    /// Host COM objects visible to the guest.
    pub com: com::ComTable,
    /// Modules that called `DisableThreadLibraryCalls`.
    pub no_thread_calls: Mutex<std::collections::HashSet<u32>>,
    /// The virtual CD-ROM drive, when a disc image is configured.
    pub cdrom: Option<CdDrive>,
    /// The global atom table.
    pub atoms: Mutex<kernel32::AtomTable>,
    pub winsock: Mutex<winsock::Winsock>,
    thread_starter: Mutex<Option<ThreadStarter>>,
    module_initializer: OnceLock<ModuleInitializer>,
    self_ref: Weak<Process>,
    /// Runs guest function pointers called from the host (see `guest_call`).
    guest_invoker: RwLock<Option<Arc<dyn guest_call::GuestInvoker>>>,
    /// Windows, messages, GDI and input.
    pub ui: ui::UiState,
}

impl Process {
    /// Creates the address space and process-wide state. No module is
    /// loaded yet (see `load_modules`).
    pub fn new(config: ProcessConfig) -> Result<Arc<Process>> {
        let mem = GuestMemory::new().context("reserving the guest address space")?;
        let loader = Loader::new(&mem, host_table())?;
        let mut heap = Heap::create(&mem, 0, 0, 0).ok_or_else(|| anyhow!("cannot create the process heap"))?;
        let process_heap = heap.handle;
        let peb = thread::create_peb(&mem, process_heap).map_err(|e| anyhow!("PEB allocation failed ({e})"))?;

        let command_line = config.command_line();
        let line_a = text::string_to_ansi(&command_line);
        let line_w = text::string_to_wide(&command_line);
        let command_line_a = heap.alloc(&mem, line_a.len() as u32 + 1, 0).context("command line")?;
        mem.write_cstr(command_line_a, &line_a)?;
        let command_line_w = heap.alloc(&mem, line_w.len() as u32 * 2 + 2, 0).context("command line")?;
        mem.write_wstr(command_line_w, &line_w)?;

        let mut heaps = Heaps::default();
        heaps.heaps.insert(process_heap, heap);
        let mut handles = HandleTable::default();
        let std_handles = [
            handles.insert(Object::Console(StdStream::Input)),
            handles.insert(Object::Console(StdStream::Output)),
            handles.insert(Object::Console(StdStream::Error)),
        ];
        let mut fs = fs::FileSystem::new(config.game_dir.clone(), &config.guest_root, &config.guest_system_dir());
        if let Some(dir) = &config.data_dir {
            fs.set_overlay(dir.clone());
        }
        let registry = regstore::RegistryStore::open(config.registry_file.clone()).context("loading the registry")?;
        let env = config.env.clone();
        let cdrom = match &config.cd_image {
            Some(image) => Some(CdDrive { letter: 'D', disc: crate::disc::Disc::open(image)? }),
            None => None,
        };
        Ok(Arc::new_cyclic(|weak| Process {
            mem,
            loader: RwLock::new(loader),
            config,
            heaps: Mutex::new(heaps),
            process_heap,
            handles: Mutex::new(handles),
            std_handles: Mutex::new(std_handles),
            fs: Mutex::new(fs),
            registry: Mutex::new(registry),
            env: Mutex::new(env),
            tls: Mutex::new(TlsSlots::default()),
            threads: Mutex::new(Threads::default()),
            suspend_requests: AtomicU32::new(0),
            resume_cv: Condvar::new(),
            sync: Mutex::new(SyncNames::default()),
            sync_cv: Condvar::new(),
            peb,
            command_line_a,
            command_line_w,
            start: Instant::now(),
            unhandled_filter: AtomicU32::new(0),
            error_mode: AtomicU32::new(0),
            com: com::ComTable::default(),
            no_thread_calls: Mutex::new(Default::default()),
            cdrom,
            atoms: Mutex::default(),
            winsock: Mutex::default(),
            thread_starter: Mutex::new(None),
            module_initializer: OnceLock::new(),
            self_ref: weak.clone(),
            guest_invoker: RwLock::new(None),
            ui: ui::UiState::default(),
        }))
    }

    /// Loads game modules from the configured system directory and binds
    /// their imports.
    pub fn load_modules(&self, names: &[&str]) -> Result<()> {
        let guest_dir = self.config.guest_system_dir();
        let host_dir = self
            .fs
            .lock()
            .unwrap()
            .resolve_in_game(&guest_dir)
            .map_err(|_| anyhow!("{} not found under {}", self.config.system_dir, self.config.game_dir.display()))?;
        let mut overrides = std::collections::HashMap::new();
        if let Some(path) = &self.config.exe_override {
            overrides.insert(crate::import_names::normalize_dll(&self.config.exe_name), path.clone());
        }
        let mut loader = self.loader.write().unwrap();
        loader.load_game(&self.mem, &host_dir, &guest_dir, names, &overrides)?;
        if let Some(exe) = loader.exe() {
            self.mem.write_u32(self.peb + thread::PEB_IMAGE_BASE, exe.base)?;
        }
        Ok(())
    }

    /// This process as an `Arc`.
    pub fn arc(&self) -> Arc<Process> {
        self.self_ref.upgrade().expect("process is alive")
    }

    /// Binds a CPU to this process.
    pub fn attach(&self, cpu: &mut Cpu) {
        cpu.mem_base = self.mem.base();
        cpu.process = (self as *const Process).cast();
    }

    /// Creates a thread's stack, TEB and CPU. The stack holds a zero return
    /// address and, for threads with an entry point, the parameter above
    /// it, as `CreateThread` lays them out.
    pub fn new_thread(&self, start: u32, parameter: u32, stack_size: u32, suspended: bool) -> Result<(u32, Box<Cpu>), u32> {
        let (reserve, commit) = {
            let loader = self.loader.read().unwrap();
            loader.exe().map_or((0x10_0000, 0x1000), |exe| (exe.stack_reserve, exe.stack_commit))
        };
        let reserve = if stack_size > reserve { stack_size } else { reserve };
        let (stack_alloc, stack_base) = thread::create_stack(&self.mem, reserve, commit)?;
        let mut threads = self.threads.lock().unwrap();
        let id = threads.next_id();
        let teb = thread::create_teb(&self.mem, self.peb, id, stack_base, stack_alloc)?;
        let mut cpu = Box::new(Cpu::new(self.mem.base()));
        self.attach(&mut cpu);
        cpu.fs_base = teb;
        let mut esp = stack_base - 0x10;
        if start != 0 {
            esp -= 4;
            let _ = self.mem.write_u32(esp, parameter);
        }
        esp -= 4;
        let _ = self.mem.write_u32(esp, 0);
        cpu.regs[ESP] = esp;
        threads.records.insert(
            id,
            ThreadRecord {
                id,
                teb,
                stack_alloc,
                stack_base,
                start,
                parameter,
                suspend_count: u32::from(suspended),
                state: if suspended { ThreadState::Suspended } else { ThreadState::Pending },
                priority: 0,
            },
        );
        threads.objects.insert(id, Waitable::new(WaitKind::Thread(id), WaitState::default()));
        Ok((id, cpu))
    }

    /// The CPU of the main thread, with the executable's stack size.
    pub fn main_thread(&self) -> Result<Box<Cpu>> {
        let (id, cpu) = self.new_thread(0, 0, 0, false).map_err(|e| anyhow!("main thread setup failed ({e})"))?;
        if let Some(record) = self.threads.lock().unwrap().records.get_mut(&id) {
            record.state = ThreadState::Running;
        }
        Ok(cpu)
    }

    /// Installs the function that runs new guest threads. Threads created
    /// before a starter exists stay pending.
    pub fn set_thread_starter(&self, starter: ThreadStarter) {
        *self.thread_starter.lock().unwrap() = Some(starter);
    }

    /// Installs the function that initializes DLLs on first `LoadLibrary`.
    pub fn set_module_initializer(&self, initializer: ModuleInitializer) {
        let _ = self.module_initializer.set(initializer);
    }

    /// Runs the module initializer, if one is installed, for `base`.
    pub fn initialize_module(&self, cpu: &mut Cpu, base: u32) {
        if let Some(init) = self.module_initializer.get() {
            init(cpu, base);
        }
    }

    pub fn has_thread_starter(&self) -> bool {
        self.thread_starter.lock().unwrap().is_some()
    }

    /// Hands a runnable thread to the starter, or parks it as pending when
    /// no starter is installed.
    pub fn start_thread(&self, id: u32, cpu: Box<Cpu>) {
        let entry = self.threads.lock().unwrap().records.get(&id).map_or(0, |r| r.start);
        let starter = self.thread_starter.lock().unwrap();
        match starter.as_ref() {
            Some(start) => {
                if let Some(record) = self.threads.lock().unwrap().records.get_mut(&id) {
                    record.state = ThreadState::Running;
                }
                start(self.arc(), cpu, entry);
            }
            None => {
                self.threads.lock().unwrap().parked.insert(id, thread::ParkedCpu(cpu));
            }
        }
    }

    /// Removes and returns the CPUs of threads that are runnable but were
    /// created before a thread starter existed, with their entry points.
    pub fn take_pending_threads(&self) -> Vec<(u32, Box<Cpu>, u32)> {
        let mut threads = self.threads.lock().unwrap();
        let ready: Vec<u32> = threads
            .parked
            .keys()
            .copied()
            .filter(|id| threads.records.get(id).is_some_and(|r| r.state == ThreadState::Pending))
            .collect();
        ready
            .into_iter()
            .filter_map(|id| {
                let cpu = threads.parked.remove(&id)?.0;
                let record = threads.records.get_mut(&id)?;
                record.state = ThreadState::Running;
                Some((id, cpu, record.start))
            })
            .collect()
    }

    /// `SuspendThread` on a running thread: raises its suspend count. The
    /// thread stops at its next host call, before running any more guest
    /// code. Returns the previous count.
    pub fn suspend_running(&self, record: &mut ThreadRecord) -> u32 {
        let previous = record.suspend_count;
        record.suspend_count += 1;
        if previous == 0 {
            self.suspend_requests.fetch_add(1, Ordering::AcqRel);
        }
        previous
    }

    /// `ResumeThread` on a running thread with a nonzero suspend count:
    /// lowers it, and lets the thread go on when it reaches zero. Returns
    /// the previous count.
    pub fn resume_running(&self, record: &mut ThreadRecord) -> u32 {
        let previous = record.suspend_count;
        record.suspend_count -= 1;
        if record.suspend_count == 0 {
            self.suspend_requests.fetch_sub(1, Ordering::AcqRel);
            self.resume_cv.notify_all();
        }
        previous
    }

    /// Blocks the calling guest thread (whose TEB is `teb`) while its
    /// suspend count is nonzero. Called on the way into and out of host
    /// calls, where the thread holds no host lock.
    pub fn stop_if_suspended(&self, teb: u32) {
        if self.suspend_requests.load(Ordering::Acquire) == 0 {
            return;
        }
        let id = thread::teb_thread_id(&self.mem, teb);
        let mut threads = self.threads.lock().unwrap();
        while threads.records.get(&id).is_some_and(|r| r.suspend_count > 0 && r.state == ThreadState::Running) {
            threads = self.resume_cv.wait(threads).unwrap();
        }
    }

    /// Records a thread's exit and wakes its waiters.
    pub fn thread_exited(&self, id: u32, code: u32) {
        let _guard = self.sync.lock().unwrap();
        let mut threads = self.threads.lock().unwrap();
        if let Some(record) = threads.records.get_mut(&id) {
            if record.state == ThreadState::Running && record.suspend_count > 0 {
                self.suspend_requests.fetch_sub(1, Ordering::AcqRel);
            }
            record.state = ThreadState::Exited(code);
        }
        if let Some(object) = threads.objects.get(&id) {
            let mut state = object.state.lock().unwrap();
            state.signaled = true;
            state.exit_code = code;
        }
        self.sync_cv.notify_all();
        drop(threads);
        drop(_guard);
        user32::window::thread_exited(self, id);
    }

    pub fn host_fn_at(&self, addr: u32) -> Option<GuestFn> {
        self.loader.read().unwrap().host_fn_at(addr)
    }

    /// Guest address `dll!symbol` binds to (`#n` names an ordinal).
    pub fn resolve_import(&self, dll: &str, symbol: &str) -> Option<u32> {
        let symbol = match symbol.strip_prefix('#').and_then(|o| o.parse().ok()) {
            Some(ordinal) => ImportSymbol::Ordinal(ordinal),
            None => ImportSymbol::Name(symbol.to_string()),
        };
        self.loader.write().unwrap().resolve_import(&self.mem, dll, &symbol)
    }

    /// Persists state, closes the host windows and ends the host process
    /// (`ExitProcess`).
    pub fn exit(&self, code: u32) -> ! {
        if let Err(error) = self.registry.lock().unwrap().save() {
            eprintln!("xiii-recomp: saving the registry failed: {error}");
        }
        // A fatal engine error ends in the C runtime's abort, many lines
        // after the engine logged it: repeat it as the last thing printed.
        let engine_error = crate::runtime::backtrace::engine_error(self);
        if let Some(error) = &engine_error {
            let _ = std::io::Write::flush(&mut std::io::stdout());
            eprintln!("\nxiii-recomp: the game stopped on an engine error (exit code {code}):\n{error}\n");
        }
        if code != 0 {
            let message = engine_error.unwrap_or_else(|| format!("The game ended with exit code {code}."));
            crate::fatal::report(&message);
        }
        crate::host::shutdown();
        std::process::exit(code as i32)
    }

    pub fn std_handle(&self, which: StdStream) -> u32 {
        let handles = self.std_handles.lock().unwrap();
        match which {
            StdStream::Input => handles[0],
            StdStream::Output => handles[1],
            StdStream::Error => handles[2],
        }
    }

    pub fn error_mode(&self) -> u32 {
        self.error_mode.load(Ordering::Relaxed)
    }
}
