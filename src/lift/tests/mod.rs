//! Tests of lifted code: guest machine code is assembled, lifted, compiled
//! and run on a small guest memory, and the resulting state is checked
//! against values derived from the Intel manual.

mod control;
mod int;
mod simd;
mod smoke;
mod x87;

use std::cell::RefCell;
use std::collections::HashMap;

use iced_x86::code_asm::{CodeAssembler, CodeLabel};
use iced_x86::{BlockEncoderOptions, IcedError};

use super::{Block, Function, JitLifter, LiftInput, LiftReport, MapResolver, guest_symbol};
use crate::cpu::{Cpu, ESP, GuestFn};

pub const MEM_SIZE: usize = 0x10_0000;
pub const CODE: u32 = 0x1000;
pub const DATA: u32 = 0x8_0000;
pub const STACK_TOP: u32 = 0xf_0000;
pub const RET_MAGIC: u32 = 0xdead_beef;
/// Where test code stores EFLAGS with `pushfd; pop [FLAGS_SLOT]`.
pub const FLAGS_SLOT: u32 = 0x7_fff0;

thread_local! {
    /// Lifted functions by (address of the machine's `Cpu`, guest address).
    static DISPATCH: RefCell<HashMap<(usize, u32), GuestFn>> = RefCell::new(HashMap::new());
    static EVENTS: RefCell<Vec<Event>> = const { RefCell::new(Vec::new()) };
}

/// Helper calls observed by a test.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Dispatch(u32),
    UnknownDispatch(u32),
    Unimplemented(u32),
    DivideError(u32),
    Interrupt(u32, u32),
}

pub fn events() -> Vec<Event> {
    EVENTS.with(|e| e.borrow().clone())
}

fn record(event: Event) {
    EVENTS.with(|e| e.borrow_mut().push(event));
}

unsafe extern "C" fn test_dispatch(cpu: *mut Cpu, target: u32) {
    match DISPATCH.with(|d| d.borrow().get(&(cpu as usize, target)).copied()) {
        Some(f) => {
            record(Event::Dispatch(target));
            // SAFETY: registered functions are lifted guest functions.
            unsafe { f(cpu) }
        }
        None => {
            record(Event::UnknownDispatch(target));
            // Behave like a function that returns immediately.
            // SAFETY: the lifted caller passes a valid Cpu.
            let cpu = unsafe { &mut *cpu };
            let slot = cpu.regs[ESP];
            // SAFETY: the stack is inside the test memory.
            cpu.ret_addr = unsafe { super::helpers::guest_u32(cpu, slot) };
            cpu.ret_slot = slot;
            cpu.regs[ESP] += 4;
        }
    }
}

extern "C" fn test_unimplemented(_cpu: *mut Cpu, eip: u32) {
    record(Event::Unimplemented(eip));
}

extern "C" fn test_divide_error(_cpu: *mut Cpu, eip: u32) {
    record(Event::DivideError(eip));
}

extern "C" fn test_interrupt(_cpu: *mut Cpu, eip: u32, vector: u32) {
    record(Event::Interrupt(eip, vector));
}

/// Helpers that record [`Event`]s instead of aborting, and a dispatch
/// through the functions registered with [`register`].
pub fn test_symbols() -> Vec<(&'static str, *const u8)> {
    vec![
        (super::helpers::DISPATCH.name, test_dispatch as *const u8),
        (super::helpers::UNIMPLEMENTED.name, test_unimplemented as *const u8),
        (super::helpers::DIVIDE_ERROR.name, test_divide_error as *const u8),
        (super::helpers::INTERRUPT.name, test_interrupt as *const u8),
    ]
}

/// Makes `f` the dispatch target for `guest` on the machine owning `cpu`.
pub fn register(cpu: &Cpu, guest: u32, f: GuestFn) {
    let key = cpu as *const Cpu as usize;
    DISPATCH.with(|d| d.borrow_mut().insert((key, guest), f));
}

pub fn clear_events() {
    EVENTS.with(|e| e.borrow_mut().clear());
}

/// Assembles 32-bit code placed at `ip`.
pub fn asm(ip: u32, body: impl FnOnce(&mut CodeAssembler) -> Result<(), IcedError>) -> Vec<u8> {
    let mut a = CodeAssembler::new(32).unwrap();
    body(&mut a).unwrap();
    a.assemble(u64::from(ip)).unwrap()
}

/// Assembles code at `ip` and returns it with the addresses of the labels
/// `body` returns.
pub fn asm_labels(
    ip: u32,
    body: impl FnOnce(&mut CodeAssembler) -> Result<Vec<CodeLabel>, IcedError>,
) -> (Vec<u8>, Vec<u32>) {
    let mut a = CodeAssembler::new(32).unwrap();
    let labels = body(&mut a).unwrap();
    let result = a
        .assemble_options(u64::from(ip), BlockEncoderOptions::RETURN_NEW_INSTRUCTION_OFFSETS)
        .unwrap();
    let addrs = labels.iter().map(|l| result.label_ip(l).unwrap() as u32).collect();
    (result.inner.code_buffer, addrs)
}

/// A guest memory, a CPU and a JIT to lift code into.
pub struct Machine {
    pub mem: Vec<u8>,
    pub cpu: Box<Cpu>,
    jit: JitLifter,
    pub switch_tables: HashMap<u32, Vec<u32>>,
    pub reports: Vec<LiftReport>,
    /// The function lifted by the last [`Machine::run`].
    pub main: Option<GuestFn>,
    /// Import slots the resolver maps to symbols.
    pub imports: HashMap<u32, String>,
    /// Entry points the resolver does not know: calls to them dispatch.
    pub unresolved: Vec<u32>,
    /// Entry points of functions that return flags.
    pub flag_returning: Vec<u32>,
}

impl Machine {
    pub fn new() -> Machine {
        clear_events();
        let mut mem = vec![0u8; MEM_SIZE];
        let mut cpu = Box::new(Cpu::new(mem.as_mut_ptr()));
        cpu.regs[ESP] = STACK_TOP;
        let jit = JitLifter::with_symbols(&test_symbols()).unwrap();
        Machine {
            mem,
            cpu,
            jit,
            switch_tables: HashMap::new(),
            reports: Vec::new(),
            main: None,
            imports: HashMap::new(),
            unresolved: Vec::new(),
            flag_returning: Vec::new(),
        }
    }

    pub fn write(&mut self, addr: u32, bytes: &[u8]) {
        self.mem[addr as usize..addr as usize + bytes.len()].copy_from_slice(bytes);
    }

    pub fn read(&self, addr: u32, len: usize) -> &[u8] {
        &self.mem[addr as usize..addr as usize + len]
    }

    pub fn w8(&mut self, addr: u32, v: u8) {
        self.write(addr, &[v]);
    }

    pub fn w16(&mut self, addr: u32, v: u16) {
        self.write(addr, &v.to_le_bytes());
    }

    pub fn w32(&mut self, addr: u32, v: u32) {
        self.write(addr, &v.to_le_bytes());
    }

    pub fn w64(&mut self, addr: u32, v: u64) {
        self.write(addr, &v.to_le_bytes());
    }

    pub fn wf32(&mut self, addr: u32, v: f32) {
        self.write(addr, &v.to_le_bytes());
    }

    pub fn wf64(&mut self, addr: u32, v: f64) {
        self.write(addr, &v.to_le_bytes());
    }

    pub fn r16(&self, addr: u32) -> u16 {
        u16::from_le_bytes(self.read(addr, 2).try_into().unwrap())
    }

    pub fn r32(&self, addr: u32) -> u32 {
        u32::from_le_bytes(self.read(addr, 4).try_into().unwrap())
    }

    pub fn r64(&self, addr: u32) -> u64 {
        u64::from_le_bytes(self.read(addr, 8).try_into().unwrap())
    }

    pub fn rf32(&self, addr: u32) -> f32 {
        f32::from_le_bytes(self.read(addr, 4).try_into().unwrap())
    }

    pub fn rf64(&self, addr: u32) -> f64 {
        f64::from_le_bytes(self.read(addr, 8).try_into().unwrap())
    }

    /// The EFLAGS image saved at [`FLAGS_SLOT`].
    pub fn saved_flags(&self) -> u32 {
        self.r32(FLAGS_SLOT)
    }

    /// Lifts the functions `[entry, end)` (one block each) already placed
    /// in memory; calls between them resolve to each other.
    pub fn lift(&mut self, functions: &[(u32, u32)]) -> Vec<GuestFn> {
        let mut resolver = MapResolver {
            imports: self.imports.clone(),
            flag_returning: self.flag_returning.iter().copied().collect(),
            ..MapResolver::default()
        };
        for &(entry, _) in functions {
            if !self.unresolved.contains(&entry) {
                resolver.functions.insert(entry, guest_symbol(entry));
            }
        }
        let mut ids = Vec::new();
        for &(entry, end) in functions {
            let function = Function { entry, blocks: vec![Block { start: entry, end }] };
            let input = LiftInput {
                function: &function,
                code: &self.mem,
                code_base: 0,
                switch_tables: &self.switch_tables,
                resume_points: &[],
            };
            let lifted = self.jit.lift(&input, &resolver, &guest_symbol(entry)).unwrap();
            self.reports.push(lifted.report);
            ids.push(lifted.id);
        }
        self.jit.finalize().unwrap();
        let fns: Vec<GuestFn> = ids.iter().map(|&id| self.jit.function(id)).collect();
        for (&(entry, _), &f) in functions.iter().zip(&fns) {
            register(&self.cpu, entry, f);
        }
        fns
    }

    /// Calls a lifted function as the guest would: pushes `args` (last
    /// first) and a return address, then runs it.
    pub fn call(&mut self, f: GuestFn, args: &[u32]) {
        for &a in args.iter().rev() {
            self.push(a);
        }
        self.push(RET_MAGIC);
        // SAFETY: `f` is lifted code and `cpu.mem_base` maps `self.mem`.
        unsafe { f(&mut *self.cpu) };
    }

    pub fn push(&mut self, v: u32) {
        self.cpu.regs[ESP] -= 4;
        let sp = self.cpu.regs[ESP];
        self.w32(sp, v);
    }

    /// Assembles `body` at [`CODE`], lifts it, runs it and checks that it
    /// returned with a plain `ret`.
    pub fn run(&mut self, body: impl FnOnce(&mut CodeAssembler) -> Result<(), IcedError>) {
        let code = asm(CODE, body);
        self.write(CODE, &code);
        let f = self.lift(&[(CODE, CODE + code.len() as u32)])[0];
        self.main = Some(f);
        let report = self.reports.last().unwrap();
        assert!(report.is_clean(), "lift report: {report:?}");
        let sp = self.cpu.regs[ESP];
        self.call(f, &[]);
        assert_eq!(self.cpu.regs[ESP], sp, "stack pointer after return");
    }
}

/// A small deterministic pseudo-random generator for test inputs.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// A 32-bit value biased towards edge cases.
    pub fn edgy(&mut self) -> u32 {
        const EDGES: [u32; 10] =
            [0, 1, 2, 0x7f, 0x80, 0xff, 0x7fff_ffff, 0x8000_0000, 0xffff_ffff, 0xffff_fffe];
        match self.next() % 4 {
            0 => EDGES[(self.next() % EDGES.len() as u64) as usize],
            _ => self.next() as u32,
        }
    }
}
