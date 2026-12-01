//! Helpers for calling host imports from tests with a hand-built guest
//! stack.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use super::{Process, ProcessConfig, host_table};
use crate::cpu::{Cpu, EAX, ESP};
use crate::mem::{GuestMemory, MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE};

/// A directory under the system temp directory, removed on drop.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new(tag: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("xiii-recomp-test-{}-{tag}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Return address pushed by the helpers; never executed.
pub const RETURN_SENTINEL: u32 = 0xCAFE_F00D;

pub struct TestEnv {
    pub dir: TempDir,
    pub process: Arc<Process>,
    pub cpu: Box<Cpu>,
    stack_top: u32,
    scratch: u32,
    scratch_used: u32,
}

const SCRATCH: u32 = 0x10_0000;

impl TestEnv {
    /// A process over an empty game directory that has a `System` folder.
    pub fn new() -> Self {
        Self::with_config(|_| {})
    }

    pub fn with_config(adjust: impl FnOnce(&mut ProcessConfig)) -> Self {
        let dir = TempDir::new("env");
        std::fs::create_dir_all(dir.path().join("System")).unwrap();
        let mut config = ProcessConfig::new(dir.path());
        adjust(&mut config);
        let process = Process::new(config).unwrap();
        let cpu = process.main_thread().unwrap();
        let stack_top = cpu.regs[ESP] - 0x1000;
        let scratch = process.mem.alloc(0, SCRATCH, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE).unwrap();
        TestEnv { dir, process, cpu, stack_top, scratch, scratch_used: 0 }
    }

    pub fn mem(&self) -> &GuestMemory {
        &self.process.mem
    }

    /// Lays out `args` and `ret` as a guest `call` would.
    pub fn push_call(&mut self, args: &[u32], ret: u32) {
        let esp = self.stack_top - 4 * (args.len() as u32 + 1);
        self.mem().write_u32(esp, ret).unwrap();
        for (i, &arg) in args.iter().enumerate() {
            self.mem().write_u32(esp + 4 + 4 * i as u32, arg).unwrap();
        }
        self.cpu.regs[ESP] = esp;
    }

    fn invoke(&mut self, dll: &str, symbol: &str, args: &[u32], stdcall: bool) -> u32 {
        let f = host_table().get(dll, symbol).unwrap_or_else(|| panic!("{dll}!{symbol} is not implemented"));
        if stdcall {
            assert_eq!(f.stack_bytes, Some(4 * args.len() as u32), "{dll}!{symbol} stdcall argument bytes");
        } else {
            assert_eq!(f.stack_bytes, None, "{dll}!{symbol} must be cdecl");
        }
        self.push_call(args, RETURN_SENTINEL);
        let esp = self.cpu.regs[ESP];
        self.cpu.regs[EAX] = 0xBAAD_F00D;
        unsafe { (f.func)(&mut *self.cpu) };
        let popped = if stdcall { 4 + 4 * args.len() as u32 } else { 4 };
        assert_eq!(self.cpu.regs[ESP], esp + popped, "{dll}!{symbol} stack cleanup");
        self.cpu.regs[EAX]
    }

    /// Calls a stdcall import and checks that it popped its arguments.
    pub fn call(&mut self, dll: &str, symbol: &str, args: &[u32]) -> u32 {
        self.invoke(dll, symbol, args, true)
    }

    /// Calls a cdecl import and checks that it left its arguments.
    pub fn call_cdecl(&mut self, dll: &str, symbol: &str, args: &[u32]) -> u32 {
        self.invoke(dll, symbol, args, false)
    }

    pub fn last_error(&self) -> u32 {
        super::thread::teb_last_error(self.mem(), self.cpu.fs_base)
    }

    pub fn set_last_error(&self, code: u32) {
        super::thread::set_teb_last_error(self.mem(), self.cpu.fs_base, code);
    }

    /// Zeroed scratch memory, 8-byte aligned.
    pub fn alloc(&mut self, size: u32) -> u32 {
        let addr = self.scratch + self.scratch_used;
        self.scratch_used += size.next_multiple_of(8);
        assert!(self.scratch_used <= SCRATCH, "test scratch exhausted");
        addr
    }

    pub fn cstr(&mut self, s: &str) -> u32 {
        let bytes = super::text::string_to_ansi(s);
        let addr = self.alloc(bytes.len() as u32 + 1);
        self.mem().write_cstr(addr, &bytes).unwrap();
        addr
    }

    pub fn wstr(&mut self, s: &str) -> u32 {
        let units = super::text::string_to_wide(s);
        let addr = self.alloc(units.len() as u32 * 2 + 2);
        self.mem().write_wstr(addr, &units).unwrap();
        addr
    }

    pub fn read_cstr(&self, addr: u32) -> String {
        super::text::ansi_to_string(&self.mem().read_cstr(addr).unwrap())
    }

    pub fn read_wstr(&self, addr: u32) -> String {
        String::from_utf16_lossy(&self.mem().read_wstr(addr).unwrap())
    }

    pub fn u32_at(&self, addr: u32) -> u32 {
        self.mem().read_u32(addr).unwrap()
    }
}
