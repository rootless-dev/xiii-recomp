//! Lifting real game modules. Runs only when `XIII_GAME_DIR` points at the
//! extracted game (the directory holding `system/`); skipped otherwise.

use std::path::PathBuf;

use super::{Event, RET_MAGIC, clear_events, events, register, test_symbols};
use crate::cpu::{Cpu, EAX, EDX, ESP, GuestFn};
use crate::lift::JitLifter;
use crate::lift::survey::{ModuleSurvey, lift_module};
use crate::pe::Image;

fn game_dir() -> Option<PathBuf> {
    let dir = std::env::var_os("XIII_GAME_DIR").map(PathBuf::from);
    if dir.is_none() {
        eprintln!("XIII_GAME_DIR is not set: skipping");
    }
    dir
}

/// Guest memory after the image: scratch data, a TEB and the stack.
const EXTRA: u32 = 0x20_0000;

/// A module mapped at its preferred base with every function lifted.
struct Loaded {
    image: Image,
    mem: Vec<u8>,
    cpu: Box<Cpu>,
    jit: JitLifter,
    survey: ModuleSurvey,
    scratch: u32,
    stack_top: u32,
}

impl Loaded {
    fn load(dir: &std::path::Path, name: &str) -> Loaded {
        let file = std::fs::read(dir.join("system").join(name)).unwrap();
        let image = Image::parse(name, &file).unwrap();
        let base = image.base;
        let mut mem = vec![0u8; (image.size_of_image + EXTRA) as usize];
        mem[..image.data.len()].copy_from_slice(&image.data);
        // Guest address `base` is the first byte of `mem`.
        let mut cpu = Box::new(Cpu::new(mem.as_mut_ptr().wrapping_sub(base as usize)));
        let mut jit = JitLifter::with_symbols(&test_symbols()).unwrap();
        let survey = lift_module(&mut jit, &image);
        jit.finalize().unwrap();
        for f in &survey.functions {
            if let Some(id) = f.id {
                register(&cpu, f.entry, jit.function(id));
            }
        }
        let scratch = base + image.size_of_image + 0x1000;
        let stack_top = base + image.size_of_image + EXTRA - 0x100;
        cpu.fs_base = scratch + 0x10_0000;
        cpu.regs[ESP] = stack_top;
        Loaded { image, mem, cpu, jit, survey, scratch, stack_top }
    }

    fn report(&self) {
        println!("{}: {}", self.image.name, self.survey.summary());
    }

    fn offset(&self, addr: u32) -> usize {
        (addr - self.image.base) as usize
    }

    fn write(&mut self, addr: u32, bytes: &[u8]) {
        let o = self.offset(addr);
        self.mem[o..o + bytes.len()].copy_from_slice(bytes);
    }

    fn read(&self, addr: u32, len: usize) -> &[u8] {
        let o = self.offset(addr);
        &self.mem[o..o + len]
    }

    fn export(&self, name: &str) -> GuestFn {
        let f = self
            .survey
            .functions
            .iter()
            .find(|f| f.names.iter().any(|n| n == name))
            .unwrap_or_else(|| panic!("{name} is not an export"));
        self.jit.function(f.id.unwrap_or_else(|| panic!("{name} did not lift")))
    }

    /// Calls a cdecl export and returns EAX; checks the stack is balanced
    /// and that no unknown code was dispatched to.
    fn call(&mut self, name: &str, args: &[u32]) -> u32 {
        let f = self.export(name);
        clear_events();
        let mut sp = self.stack_top;
        for &a in args.iter().rev() {
            sp -= 4;
            self.write(sp, &a.to_le_bytes());
        }
        sp -= 4;
        self.write(sp, &RET_MAGIC.to_le_bytes());
        self.cpu.regs[ESP] = sp;
        // SAFETY: `f` is lifted code and `cpu.mem_base` maps `self.mem`.
        unsafe { f(&mut *self.cpu) };
        let unknown: Vec<_> =
            events().into_iter().filter(|e| !matches!(e, Event::Dispatch(_))).collect();
        assert!(unknown.is_empty(), "{name}: {unknown:x?}");
        assert_eq!(self.cpu.regs[ESP], sp + 4, "{name}: stack after return");
        self.cpu.regs[EAX]
    }

    fn cstr(&mut self, at: u32, s: &str) -> u32 {
        let mut bytes = s.as_bytes().to_vec();
        bytes.push(0);
        self.write(at, &bytes);
        at
    }

    /// Calls a function returning a double in ST0 and pops it.
    fn call_f64(&mut self, name: &str, x: f64) -> f64 {
        let bits = x.to_bits();
        self.call(name, &[bits as u32, (bits >> 32) as u32]);
        assert_eq!(self.cpu.fpu_top, 7, "{name}: result in ST0");
        let v = self.cpu.fpu[7];
        self.cpu.fpu_top = 0;
        self.cpu.fpu_tags = 0;
        v
    }
}

#[test]
fn lift_msvcr70_and_run_leaf_functions() {
    let Some(dir) = game_dir() else { return };
    let mut m = Loaded::load(&dir, "msvcr70.dll");
    m.report();
    assert_eq!(m.survey.failed(), 0);
    assert!(m.survey.clean() * 100 / m.survey.functions.len() >= 95);

    let s = m.scratch;
    let hello = m.cstr(s, "hello, world");
    assert_eq!(m.call("strlen", &[hello]), 12);

    let src: Vec<u8> = (0..203u32).map(|i| (i * 7 + 3) as u8).collect();
    m.write(s + 0x101, &src);
    let ret = m.call("memcpy", &[s + 0x402, s + 0x101, 203]);
    assert_eq!(ret, s + 0x402);
    assert_eq!(m.read(s + 0x402, 203), src.as_slice());

    let (a, b, c) = (m.cstr(s + 0x600, "abc"), m.cstr(s + 0x610, "abd"), m.cstr(s + 0x620, "abc"));
    assert!((m.call("strcmp", &[a, b]) as i32) < 0);
    assert!((m.call("strcmp", &[b, a]) as i32) > 0);
    assert_eq!(m.call("strcmp", &[a, c]), 0);

    // atoi is not run: it starts with _getptd, which needs TlsGetValue.

    assert_eq!(m.call("abs", &[(-7i32) as u32]), 7);
    assert_eq!(m.call("abs", &[0x8000_0000]), 0x8000_0000);

    // _ftol truncates ST0 into EDX:EAX and pops it.
    m.cpu.fpu_top = 7;
    m.cpu.fpu[7] = -3.75;
    m.cpu.fpu_tags = 0x80;
    assert_eq!(m.call("_ftol", &[]) as i32, -3);
    assert_eq!(m.cpu.regs[EDX], 0xffff_ffff);
    assert_eq!(m.cpu.fpu_top, 0);

    assert_eq!(m.call_f64("floor", -2.5), -3.0);
    assert_eq!(m.call_f64("floor", 7.0), 7.0);
    assert_eq!(m.call_f64("ceil", 1.25), 2.0);
    assert_eq!(m.call_f64("sqrt", 2.0), 2f64.sqrt());
    assert_eq!(m.call_f64("fabs", -0.5), 0.5);

    // _strupr is not run either: it also starts with _getptd.
    let text = m.cstr(s + 0x800, "Lift Me");
    assert_eq!(m.call("strchr", &[text, u32::from(b'M')]), text + 5);
    assert_eq!(m.call("strchr", &[text, u32::from(b'z')]), 0);
    assert_eq!(m.call("memset", &[s + 0x900, 0xab, 37]), s + 0x900);
    assert!(m.read(s + 0x900, 37).iter().all(|&b| b == 0xab));
    assert_eq!(m.read(s + 0x900 + 37, 1), [0]);
    assert_eq!(m.call("strcpy", &[s + 0xa01, text]), s + 0xa01);
    assert_eq!(m.call("strcat", &[s + 0xa01, hello]), s + 0xa01);
    assert_eq!(m.read(s + 0xa01, 20), b"Lift Mehello, world\0");
    assert!((m.call("memcmp", &[s + 0x101, s + 0x402, 203]) as i32) == 0);
    assert!((m.call("memcmp", &[a, b, 3]) as i32) < 0);
    assert_eq!(m.call("strncmp", &[a, b, 2]), 0);
}

#[test]
fn lift_core() {
    let Some(dir) = game_dir() else { return };
    let m = Loaded::load(&dir, "Core.dll");
    m.report();
    assert_eq!(m.survey.failed(), 0);
    assert!(m.survey.clean() * 100 / m.survey.functions.len() >= 95);
}
