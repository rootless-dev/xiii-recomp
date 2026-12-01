//! Exceptions and non-local transfers on hand-assembled guest programs,
//! run through the whole pipeline (analysis, lifting, dispatch, SEH).

use std::collections::HashMap;
use std::sync::Arc;

use iced_x86::code_asm::*;
use iced_x86::{BlockEncoderOptions, IcedError};

use super::runner::{self, RunOptions};
use super::{Runtime, Unwind, Unwinding, call_guest, thread_state};
use crate::analysis::testing::{BASE, ImageBuilder, RDATA, TEXT};
use crate::cpu::{EBX, EDI, ESI};
use crate::mem::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE};
use crate::win32::testing::TestEnv;
use crate::win32::thread::TEB_EXCEPTION_LIST;

/// Guest data the test programs use, at a fixed address.
pub const DATA: u32 = 0x2000_0000;
const PLACEHOLDER: u32 = 0x7FFF_FF00;

/// Two-pass assembler with named labels whose addresses can be used as
/// immediates (`push offset label`).
pub struct Asm {
    pub a: CodeAssembler,
    labels: HashMap<&'static str, CodeLabel>,
    known: HashMap<&'static str, u32>,
}

impl Asm {
    pub fn label(&mut self, name: &'static str) -> CodeLabel {
        *self.labels.entry(name).or_insert_with(|| self.a.create_label())
    }

    pub fn here(&mut self, name: &'static str) -> Result<(), IcedError> {
        let mut label = self.label(name);
        self.a.set_label(&mut label)?;
        self.labels.insert(name, label);
        Ok(())
    }

    /// Address of a label, known from the previous pass.
    pub fn addr(&self, name: &str) -> u32 {
        self.known.get(name).copied().unwrap_or(PLACEHOLDER)
    }
}

/// Assembles `body` at `ip` twice so that label addresses can be used as
/// immediates. Returns the code and the label addresses.
pub fn assemble(ip: u32, body: impl Fn(&mut Asm) -> Result<(), IcedError>) -> (Vec<u8>, HashMap<&'static str, u32>) {
    let mut known = HashMap::new();
    for pass in 0..3 {
        let mut asm = Asm { a: CodeAssembler::new(32).unwrap(), labels: HashMap::new(), known: known.clone() };
        body(&mut asm).unwrap();
        let labels = asm.labels.clone();
        let result = asm.a.assemble_options(u64::from(ip), BlockEncoderOptions::RETURN_NEW_INSTRUCTION_OFFSETS).unwrap();
        let addrs: HashMap<&'static str, u32> =
            labels.iter().map(|(&name, label)| (name, result.label_ip(label).unwrap() as u32)).collect();
        if pass > 0 && addrs == known {
            return (result.inner.code_buffer, addrs);
        }
        known = addrs;
    }
    panic!("label addresses did not settle");
}

/// A test program loaded into a fresh process and recompiled.
pub struct Program {
    pub env: TestEnv,
    pub runtime: Arc<Runtime>,
    pub labels: HashMap<&'static str, u32>,
}

impl Program {
    /// `imports` are `(dll, symbol)` pairs; their IAT slots are
    /// [`iat_slot`]`(i)`. `entries` name the labels to treat as exported
    /// functions.
    pub fn build(
        imports: &[(&str, &str)],
        entries: &[&str],
        extra_modules: &[&str],
        body: impl Fn(&mut Asm) -> Result<(), IcedError>,
    ) -> Program {
        let (code, labels) = assemble(BASE + TEXT, body);
        let mut builder = ImageBuilder::new(&code).named("prog.dll");
        for (dll, symbol) in imports {
            builder = builder.import_from(dll, symbol);
        }
        for name in entries {
            builder = builder.export(labels[name] - BASE);
        }
        let image = builder.build();
        let env = match std::env::var_os("XIII_GAME_DIR").filter(|_| !extra_modules.is_empty()) {
            Some(game) => TestEnv::with_config(|config| config.game_dir = game.into()),
            None => TestEnv::new(),
        };
        let process = env.process.clone();
        if !extra_modules.is_empty() {
            process.load_modules(extra_modules).unwrap();
        }
        process
            .loader
            .write()
            .unwrap()
            .load_images(&process.mem, vec![(image, "C:\\XIII\\System\\prog.dll".into())])
            .unwrap();
        process.mem.alloc(DATA, 0x1_0000, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE).unwrap();
        let mut options = RunOptions { threads: 2, verify: true, ..RunOptions::default() };
        if std::env::var_os("XIII_TEST_TRACE").is_some() {
            options.trace = super::trace::Trace { imports: true, calls: true };
        }
        let (runtime, _) = runner::build(&process, &options).unwrap();
        let runtime = Arc::new(runtime);
        runner::start(&runtime);
        Program { env, runtime, labels }
    }

    pub fn data(&self, offset: u32) -> u32 {
        self.env.process.mem.read_u32(DATA + offset).unwrap()
    }

    /// Calls the function at `label` on the test thread; returns its EAX or
    /// the non-local transfer that ended it.
    pub fn call(&mut self, label: &str, args: &[u32]) -> Result<u32, Unwind> {
        let target = self.labels[label];
        let runtime = self.runtime.clone();
        let cpu = &mut *self.env.cpu;
        runner::with_thread(&runtime, cpu, |cpu| {
            // SAFETY: the CPU runs on this thread under the runtime.
            match unsafe { call_guest(cpu, target, args) } {
                Ok(value) => Ok(value),
                Err(Unwinding) => Err(unsafe { thread_state(cpu) }.unwrap().unwind.take().unwrap()),
            }
        })
    }

    pub fn chain_head(&self) -> u32 {
        self.env.process.mem.read_u32(self.env.cpu.fs_base + TEB_EXCEPTION_LIST).unwrap()
    }
}

/// Guest address of the IAT slot of import `index`.
pub fn iat_slot(index: u32) -> u32 {
    BASE + RDATA + 4 * index
}

const KERNEL32_IMPORTS: &[(&str, &str)] =
    &[("KERNEL32.dll", "RaiseException"), ("KERNEL32.dll", "RtlUnwind"), ("KERNEL32.dll", "ExitThread")];
fn raise_exception() -> AsmMemoryOperand {
    dword_ptr(iat_slot(0))
}
fn rtl_unwind() -> AsmMemoryOperand {
    dword_ptr(iat_slot(1))
}
fn exit_thread() -> AsmMemoryOperand {
    dword_ptr(iat_slot(2))
}

// Offsets of the test programs' globals in `DATA`.
const MARK: u32 = 0x00;
const CODE: u32 = 0x04;
const SAVED_ESP: u32 = 0x08;
const SAVED_EBP: u32 = 0x0C;
const UNWOUND: u32 = 0x10;
const SEARCHED: u32 = 0x14;
const INFO0: u32 = 0x18;
const INFO1: u32 = 0x1C;
const OUTER_ESP: u32 = 0x20;
const OUTER_EBP: u32 = 0x24;
const ADDRESS: u32 = 0x28;

fn at(offset: u32) -> AsmMemoryOperand {
    dword_ptr(DATA + offset)
}

/// A frame function: registers `handler` on the SEH chain, records its
/// ESP/EBP for the handler, calls `callee`, and has a continuation `cont`
/// (address taken by the handler) that unlinks the registration and
/// returns `value`. With `jump_to_cont`, the normal path jumps to the
/// continuation, as compiled `try` blocks do.
fn frame_function(
    s: &mut Asm,
    name: &'static str,
    handler: &'static str,
    callee: &'static str,
    cont: &'static str,
    value: u32,
    saved: (u32, u32),
    jump_to_cont: bool,
) -> Result<(), IcedError> {
    s.here(name)?;
    s.a.push(ebp)?;
    s.a.mov(ebp, esp)?;
    s.a.push(ebx)?;
    s.a.push(esi)?;
    s.a.push(edi)?;
    let h = s.addr(handler);
    s.a.push(h as i32)?;
    s.a.push(dword_ptr(0u32).fs())?;
    s.a.mov(dword_ptr(0u32).fs(), esp)?;
    s.a.mov(at(saved.0), esp)?;
    s.a.mov(at(saved.1), ebp)?;
    s.a.mov(ebx, 0x0BAD_0001u32)?;
    s.a.mov(esi, 0x0BAD_0002u32)?;
    s.a.mov(edi, 0x0BAD_0003u32)?;
    let callee = s.label(callee);
    s.a.call(callee)?;
    s.a.mov(at(MARK), 0xBAD0u32)?;
    if jump_to_cont {
        let c = s.label(cont);
        s.a.jmp(c)?;
        s.a.int3()?;
    }
    s.here(cont)?;
    s.a.mov(eax, dword_ptr(esp))?;
    s.a.mov(dword_ptr(0u32).fs(), eax)?;
    s.a.add(esp, 8)?;
    s.a.mov(eax, value)?;
    s.a.pop(edi)?;
    s.a.pop(esi)?;
    s.a.pop(ebx)?;
    s.a.pop(ebp)?;
    s.a.ret()
}

/// A handler that takes every exception: records the code and the first
/// two parameters, unwinds to its frame with `RtlUnwind` and jumps to
/// `cont` with the frame's saved ESP/EBP (a C++ catch continuation).
fn catching_handler(s: &mut Asm, name: &'static str, cont: &'static str, saved: (u32, u32)) -> Result<(), IcedError> {
    let (after_unwind, search_name) = match name {
        "handler" => ("handler_unwound", "handler_search"),
        _ => ("outer_handler_unwound", "outer_handler_search"),
    };
    let search = s.label(search_name);
    s.here(name)?;
    s.a.push(ebp)?;
    s.a.mov(ebp, esp)?;
    s.a.mov(eax, dword_ptr(ebp + 8))?;
    s.a.test(dword_ptr(eax + 4), 6)?;
    s.a.jnz(search)?;
    s.a.mov(ecx, dword_ptr(eax))?;
    s.a.mov(at(CODE), ecx)?;
    s.a.mov(ecx, dword_ptr(eax + 20))?;
    s.a.mov(at(INFO0), ecx)?;
    s.a.mov(ecx, dword_ptr(eax + 24))?;
    s.a.mov(at(INFO1), ecx)?;
    s.a.mov(ecx, dword_ptr(eax + 12))?;
    s.a.mov(at(ADDRESS), ecx)?;
    s.a.push(0)?;
    s.a.push(eax)?;
    let ret = s.addr(after_unwind);
    s.a.push(ret as i32)?;
    s.a.push(dword_ptr(ebp + 12))?;
    s.a.call(rtl_unwind())?;
    s.here(after_unwind)?;
    s.a.mov(esp, at(saved.0))?;
    s.a.mov(ebp, at(saved.1))?;
    let c = s.addr(cont);
    s.a.mov(eax, c)?;
    s.a.jmp(eax)?;
    s.here(search_name)?;
    s.a.mov(eax, 1)?;
    s.a.pop(ebp)?;
    s.a.ret()
}

/// A registration handler that counts dispatch calls in `SEARCHED` and
/// unwind calls in `UNWOUND` (a frame with destructors) and never takes
/// the exception.
fn counting_handler(s: &mut Asm) -> Result<(), IcedError> {
    let unwinding = s.label("counting_unwinding");
    s.here("counting_handler")?;
    s.a.mov(eax, dword_ptr(esp + 4))?;
    s.a.test(dword_ptr(eax + 4), 6)?;
    s.a.jnz(unwinding)?;
    s.a.inc(at(SEARCHED))?;
    s.a.mov(eax, 1)?;
    s.a.ret()?;
    s.here("counting_unwinding")?;
    s.a.inc(at(UNWOUND))?;
    s.a.mov(eax, 1)?;
    s.a.ret()
}

/// `middle` registers the counting handler, calls `raiser` and unlinks.
fn middle_with_registration(s: &mut Asm) -> Result<(), IcedError> {
    s.here("middle")?;
    s.a.push(ebp)?;
    s.a.mov(ebp, esp)?;
    let h = s.addr("counting_handler");
    s.a.push(h as i32)?;
    s.a.push(dword_ptr(0u32).fs())?;
    s.a.mov(dword_ptr(0u32).fs(), esp)?;
    s.a.push(0x55)?;
    let raiser = s.label("raiser");
    s.a.call(raiser)?;
    s.a.mov(at(MARK), 0xBAD1u32)?;
    s.a.add(esp, 4)?;
    s.a.mov(eax, dword_ptr(esp))?;
    s.a.mov(dword_ptr(0u32).fs(), eax)?;
    s.a.leave()?;
    s.a.ret()
}

/// `raiser` raises `0xE0001234` with two parameters.
fn raiser(s: &mut Asm) -> Result<(), IcedError> {
    s.here("raiser")?;
    s.a.push(0x2222)?;
    s.a.push(0x1111)?;
    s.a.mov(eax, esp)?;
    s.a.push(eax)?;
    s.a.push(2)?;
    s.a.push(0)?;
    s.a.push(0xE000_1234u32 as i32)?;
    s.a.call(raise_exception())?;
    s.a.mov(at(MARK), 0xBAD2u32)?;
    s.a.add(esp, 8)?;
    s.a.ret()
}

fn throw_program(jump_to_cont: bool) -> Program {
    Program::build(KERNEL32_IMPORTS, &["frame"], &[], move |s| {
        frame_function(s, "frame", "handler", "middle", "cont", 42, (SAVED_ESP, SAVED_EBP), jump_to_cont)?;
        catching_handler(s, "handler", "cont", (SAVED_ESP, SAVED_EBP))?;
        counting_handler(s)?;
        middle_with_registration(s)?;
        raiser(s)
    })
}

fn check_caught(p: &mut Program) {
    let head = p.chain_head();
    let regs = p.env.cpu.regs;
    assert_eq!(p.call("frame", &[]), Ok(42));
    assert_eq!(p.data(MARK), 0, "code after a raise ran");
    assert_eq!(p.data(CODE), 0xE000_1234);
    assert_eq!((p.data(INFO0), p.data(INFO1)), (0x1111, 0x2222));
    assert_eq!(p.data(SEARCHED), 1, "the inner frame's handler is searched once");
    assert_eq!(p.data(UNWOUND), 1, "the inner frame is unwound once");
    assert_eq!(p.chain_head(), head, "registrations are all unlinked");
    let after = p.env.cpu.regs;
    assert_eq!((after[EBX], after[ESI], after[EDI]), (regs[EBX], regs[ESI], regs[EDI]), "callee-saved registers");
}

#[test]
fn catch_continuation_resumes_the_frame_that_holds_it() {
    let mut p = throw_program(true);
    let cont = p.labels["cont"];
    assert!(p.runtime.code.can_resume(p.labels["frame"], cont), "the continuation is a resume point");
    check_caught(&mut p);
}

#[test]
fn catch_continuation_outside_the_blocks_reenters_the_frame() {
    let mut p = throw_program(false);
    check_caught(&mut p);
}

/// An `__except` block: the handler *calls* the block, which resets ESP to
/// its frame and returns from the frame's function.
#[test]
fn except_block_called_by_the_handler_returns_from_its_function() {
    let mut p = Program::build(KERNEL32_IMPORTS, &["frame"], &[], |s| {
        frame_function(s, "frame", "handler", "middle", "cont", 42, (SAVED_ESP, SAVED_EBP), true)?;
        // Handler: unwind, then call the except block.
        let search = s.label("handler_search");
        s.here("handler")?;
        s.a.push(ebp)?;
        s.a.mov(ebp, esp)?;
        s.a.mov(eax, dword_ptr(ebp + 8))?;
        s.a.test(dword_ptr(eax + 4), 6)?;
        s.a.jnz(search)?;
        s.a.mov(ecx, dword_ptr(eax))?;
        s.a.mov(at(CODE), ecx)?;
        s.a.push(0)?;
        s.a.push(eax)?;
        let ret = s.addr("handler_unwound");
        s.a.push(ret as i32)?;
        s.a.push(dword_ptr(ebp + 12))?;
        s.a.call(rtl_unwind())?;
        s.here("handler_unwound")?;
        let block = s.label("except_block");
        s.a.call(block)?;
        s.a.mov(at(MARK), 0xBAD3u32)?;
        s.here("handler_search")?;
        s.a.mov(eax, 1)?;
        s.a.pop(ebp)?;
        s.a.ret()?;
        // The except block: frame state back, unlink, return 77.
        s.here("except_block")?;
        s.a.mov(esp, at(SAVED_ESP))?;
        s.a.mov(ebp, at(SAVED_EBP))?;
        s.a.mov(eax, dword_ptr(esp))?;
        s.a.mov(dword_ptr(0u32).fs(), eax)?;
        s.a.add(esp, 8)?;
        s.a.mov(eax, 77)?;
        s.a.pop(edi)?;
        s.a.pop(esi)?;
        s.a.pop(ebx)?;
        s.a.pop(ebp)?;
        s.a.ret()?;
        counting_handler(s)?;
        middle_with_registration(s)?;
        raiser(s)
    });
    let head = p.chain_head();
    assert_eq!(p.call("frame", &[]), Ok(77));
    assert_eq!(p.data(MARK), 0);
    assert_eq!(p.data(CODE), 0xE000_1234);
    assert_eq!(p.data(UNWOUND), 1);
    assert_eq!(p.chain_head(), head);
}

/// A handler raising a second exception while handling the first (a
/// rethrow from a catch block): the dispatcher's own registration marks it
/// as nested, the outer frame takes it, and unwinding passes the inner
/// frame's handler once.
#[test]
fn exception_raised_inside_a_handler_is_caught_further_out() {
    let mut p = Program::build(KERNEL32_IMPORTS, &["outer"], &[], |s| {
        frame_function(s, "outer", "outer_handler", "frame", "outer_cont", 99, (OUTER_ESP, OUTER_EBP), true)?;
        catching_handler(s, "outer_handler", "outer_cont", (OUTER_ESP, OUTER_EBP))?;
        // `frame` registers `rethrowing` and calls `raiser`.
        s.here("frame")?;
        s.a.push(ebp)?;
        s.a.mov(ebp, esp)?;
        let h = s.addr("rethrowing");
        s.a.push(h as i32)?;
        s.a.push(dword_ptr(0u32).fs())?;
        s.a.mov(dword_ptr(0u32).fs(), esp)?;
        let r = s.label("raiser");
        s.a.call(r)?;
        s.a.mov(at(MARK), 0xBAD4u32)?;
        s.a.leave()?;
        s.a.ret()?;
        // `rethrowing`: on first sight of 0xE0001234 raise 0xE0005678;
        // ignore everything else; count unwinds.
        let unwinding = s.label("rethrowing_unwind");
        let pass = s.label("rethrowing_pass");
        s.here("rethrowing")?;
        s.a.mov(eax, dword_ptr(esp + 4))?;
        s.a.test(dword_ptr(eax + 4), 6)?;
        s.a.jnz(unwinding)?;
        s.a.cmp(dword_ptr(eax), 0xE000_1234u32 as i32)?;
        s.a.jne(pass)?;
        s.a.inc(at(SEARCHED))?;
        s.a.push(0)?;
        s.a.push(0)?;
        s.a.push(1)?;
        s.a.push(0xE000_5678u32 as i32)?;
        s.a.call(raise_exception())?;
        s.a.mov(at(MARK), 0xBAD5u32)?;
        s.here("rethrowing_pass")?;
        s.a.mov(eax, 1)?;
        s.a.ret()?;
        s.here("rethrowing_unwind")?;
        s.a.inc(at(UNWOUND))?;
        s.a.mov(eax, 1)?;
        s.a.ret()?;
        raiser(s)
    });
    let head = p.chain_head();
    assert_eq!(p.call("outer", &[]), Ok(99));
    assert_eq!(p.data(MARK), 0);
    assert_eq!(p.data(CODE), 0xE000_5678, "the outer frame takes the second exception");
    assert_eq!(p.data(SEARCHED), 1);
    assert_eq!(p.data(UNWOUND), 1);
    assert_eq!(p.chain_head(), head);
}

fn fault_program(framed: bool, write: bool) -> Program {
    Program::build(KERNEL32_IMPORTS, &["frame"], &[], move |s| {
        frame_function(s, "frame", "handler", "faulting", "cont", 5, (SAVED_ESP, SAVED_EBP), true)?;
        catching_handler(s, "handler", "cont", (SAVED_ESP, SAVED_EBP))?;
        s.here("nothing")?;
        s.a.ret()?;
        s.here("faulting")?;
        if framed {
            // A host frame with saved registers: calls before the fault.
            s.a.push(ebp)?;
            s.a.mov(ebp, esp)?;
            let n = s.label("nothing");
            s.a.call(n)?;
            s.a.call(n)?;
        } else {
            s.a.nop()?;
        }
        s.here("fault_at")?;
        if write {
            s.a.mov(dword_ptr(0x24u32), 1)?;
        } else {
            s.a.mov(eax, dword_ptr(0x10u32))?;
        }
        s.a.mov(at(MARK), 0xBAD6u32)?;
        if framed {
            s.a.pop(ebp)?;
        }
        s.a.ret()
    })
}

#[test]
fn access_violations_become_guest_exceptions() {
    for (framed, write) in [(false, false), (true, false), (true, true)] {
        let mut p = fault_program(framed, write);
        let head = p.chain_head();
        assert_eq!(p.call("frame", &[]), Ok(5), "framed {framed}, write {write}");
        assert_eq!(p.data(MARK), 0);
        assert_eq!(p.data(CODE), super::seh::STATUS_ACCESS_VIOLATION);
        assert_eq!((p.data(INFO0), p.data(INFO1)), if write { (1, 0x24) } else { (0, 0x10) });
        assert_eq!(p.data(ADDRESS), p.labels["fault_at"], "exception address");
        assert_eq!(p.chain_head(), head);
    }
}

#[test]
fn exit_thread_abandons_every_frame() {
    let mut p = Program::build(KERNEL32_IMPORTS, &["outer"], &[], |s| {
        s.here("outer")?;
        s.a.push(ebp)?;
        s.a.mov(ebp, esp)?;
        let inner = s.label("inner");
        s.a.call(inner)?;
        s.a.mov(at(MARK), 0xBAD7u32)?;
        s.a.pop(ebp)?;
        s.a.ret()?;
        s.here("inner")?;
        s.a.push(9)?;
        s.a.call(exit_thread())?;
        s.a.mov(at(MARK), 0xBAD8u32)?;
        s.a.ret()
    });
    assert!(matches!(p.call("outer", &[]), Err(Unwind::Exit { code: 9 })));
    assert_eq!(p.data(MARK), 0);
}

// ---- C++ exceptions through the game's msvcr70 ----

/// Guest addresses of the C++ exception structures, in `DATA`.
mod eh {
    use super::DATA;
    pub const TYPE_INT: u32 = DATA + 0x100;
    pub const CATCHABLE: u32 = DATA + 0x120;
    pub const CATCHABLE_ARRAY: u32 = DATA + 0x140;
    pub const THROW_INFO: u32 = DATA + 0x150;
    pub const OBJECT: u32 = DATA + 0x160;
    /// What a catch clause catches: a type descriptor, or 0 for `...`.
    pub const CATCH_INT: u32 = TYPE_INT;
    pub const CATCH_ALL: u32 = 0;
    pub const CATCH_FLOAT: u32 = TYPE_FLOAT;
    /// `HandlerType` of the outer and inner frames' catch clauses.
    pub const OUTER_HANDLER: u32 = DATA + 0x300;
    pub const INNER_HANDLER: u32 = DATA + 0x320;
    pub const OUTER_TRY: u32 = DATA + 0x1A0;
    pub const OUTER_UNWIND: u32 = DATA + 0x1C0;
    pub const OUTER_INFO: u32 = DATA + 0x1D0;
    pub const MID_UNWIND: u32 = DATA + 0x200;
    pub const MID_INFO: u32 = DATA + 0x210;
    pub const INNER_TRY: u32 = DATA + 0x240;
    pub const INNER_UNWIND: u32 = DATA + 0x260;
    pub const INNER_INFO: u32 = DATA + 0x270;
    pub const TYPE_FLOAT: u32 = DATA + 0x2A0;
    pub const RESULT: u32 = DATA + 0x2C0;
    pub const CAUGHT_OUTER: u32 = DATA + 0x2C4;
    pub const CAUGHT_INNER: u32 = DATA + 0x2C8;
    pub const DESTRUCTED: u32 = DATA + 0x2CC;
    pub const MARK: u32 = DATA + 0x2D0;
    pub const INNER_RETHROWS: u32 = DATA + 0x2DC;
}

const CXX_IMPORTS: &[(&str, &str)] = &[("msvcr70.dll", "_CxxThrowException"), ("msvcr70.dll", "__CxxFrameHandler")];
const EH_MAGIC: u32 = 0x1993_0520;

/// MSVC 7 frame prologue: `[ebp-4]` state, `[ebp-8]` handler thunk,
/// `[ebp-0Ch]` next registration, `[ebp-10h]` saved ESP.
fn eh_prologue(s: &mut Asm, thunk: &'static str) -> Result<(), IcedError> {
    s.a.push(ebp)?;
    s.a.mov(ebp, esp)?;
    s.a.push(-1)?;
    let t = s.addr(thunk);
    s.a.push(t as i32)?;
    s.a.mov(eax, dword_ptr(0u32).fs())?;
    s.a.push(eax)?;
    s.a.mov(dword_ptr(0u32).fs(), esp)?;
    s.a.push(ecx)?;
    s.a.push(ebx)?;
    s.a.push(esi)?;
    s.a.push(edi)?;
    s.a.mov(dword_ptr(ebp - 0x10), esp)
}

fn eh_epilogue(s: &mut Asm) -> Result<(), IcedError> {
    s.a.mov(ecx, dword_ptr(ebp - 0xC))?;
    s.a.mov(dword_ptr(0u32).fs(), ecx)?;
    s.a.pop(edi)?;
    s.a.pop(esi)?;
    s.a.pop(ebx)?;
    s.a.mov(esp, ebp)?;
    s.a.pop(ebp)?;
    s.a.ret()
}

/// `__ehhandler$` thunk: `mov eax, FuncInfo; jmp __CxxFrameHandler`.
fn eh_thunk(s: &mut Asm, name: &'static str, info: u32) -> Result<(), IcedError> {
    s.here(name)?;
    s.a.mov(eax, info)?;
    s.a.jmp(dword_ptr(iat_slot(1)))
}

fn cxx_program() -> Option<Program> {
    std::env::var_os("XIII_GAME_DIR")?;
    let mut p = Program::build(
        CXX_IMPORTS,
        &["outer", "catch_outer", "catch_inner", "destructor"],
        &["msvcr70.dll"],
        |s| {
            // outer: try { mid() } catch (<OUTER_HANDLER>) { caught_outer++ }
            s.here("outer")?;
            eh_prologue(s, "outer_thunk")?;
            s.a.mov(dword_ptr(ebp - 4), 0)?;
            let mid = s.label("mid");
            s.a.call(mid)?;
            s.a.mov(dword_ptr(ebp - 4), -1)?;
            let after = s.label("outer_after");
            s.a.jmp(after)?;
            // Catch funclets run in the catch state (1), outside the try.
            s.here("catch_outer")?;
            s.a.mov(dword_ptr(ebp - 4), 1)?;
            s.a.inc(dword_ptr(eh::CAUGHT_OUTER))?;
            let a = s.addr("outer_after");
            s.a.mov(eax, a)?;
            s.a.ret()?;
            s.here("outer_after")?;
            s.a.mov(eax, dword_ptr(eh::RESULT))?;
            eh_epilogue(s)?;
            eh_thunk(s, "outer_thunk", eh::OUTER_INFO)?;

            // mid: an object with a destructor lives across inner().
            s.here("mid")?;
            eh_prologue(s, "mid_thunk")?;
            s.a.mov(dword_ptr(ebp - 4), 0)?;
            let inner = s.label("inner");
            s.a.call(inner)?;
            s.a.mov(dword_ptr(ebp - 4), -1)?;
            eh_epilogue(s)?;
            s.here("destructor")?;
            s.a.inc(dword_ptr(eh::DESTRUCTED))?;
            s.a.ret()?;
            eh_thunk(s, "mid_thunk", eh::MID_INFO)?;

            // inner: try { throw 0x42; } catch (<INNER_HANDLER>) {
            //   caught_inner++; if (inner_rethrows) throw; }
            s.here("inner")?;
            eh_prologue(s, "inner_thunk")?;
            s.a.mov(dword_ptr(ebp - 4), 0)?;
            s.a.push(eh::THROW_INFO)?;
            s.a.push(eh::OBJECT)?;
            s.a.call(dword_ptr(iat_slot(0)))?;
            s.a.mov(dword_ptr(eh::MARK), 0xBAD2u32)?;
            s.here("inner_after")?;
            s.a.mov(dword_ptr(ebp - 4), -1)?;
            eh_epilogue(s)?;
            let done = s.label("catch_inner_done");
            s.here("catch_inner")?;
            s.a.mov(dword_ptr(ebp - 4), 1)?;
            s.a.inc(dword_ptr(eh::CAUGHT_INNER))?;
            s.a.cmp(dword_ptr(eh::INNER_RETHROWS), 0)?;
            s.a.je(done)?;
            s.a.push(0)?;
            s.a.push(0)?;
            s.a.call(dword_ptr(iat_slot(0)))?;
            s.here("catch_inner_done")?;
            let a = s.addr("inner_after");
            s.a.mov(eax, a)?;
            s.a.ret()?;
            eh_thunk(s, "inner_thunk", eh::INNER_INFO)
        },
    );
    if std::env::var_os("XIII_TEST_LABELS").is_some() {
        let mut labels: Vec<_> = p.labels.iter().collect();
        labels.sort_by_key(|(_, a)| **a);
        eprintln!("{labels:x?}");
    }
    let mem = &p.env.process.mem;
    let w = |addr: u32, values: &[u32]| {
        for (i, v) in values.iter().enumerate() {
            mem.write_u32(addr + 4 * i as u32, *v).unwrap();
        }
    };
    let l = |name: &str| p.labels[name];
    w(eh::TYPE_INT, &[DATA + 0x3F0, 0, u32::from_le_bytes(*b".H\0\0")]);
    w(eh::TYPE_FLOAT, &[DATA + 0x3F0, 0, u32::from_le_bytes(*b".M\0\0")]);
    w(eh::CATCHABLE, &[1, eh::TYPE_INT, 0, u32::MAX, 0, 4, 0]);
    w(eh::CATCHABLE_ARRAY, &[1, eh::CATCHABLE]);
    w(eh::THROW_INFO, &[0, 0, 0, eh::CATCHABLE_ARRAY]);
    w(eh::OBJECT, &[0x42]);
    w(eh::OUTER_UNWIND, &[u32::MAX, 0, u32::MAX, 0]);
    w(eh::OUTER_INFO, &[EH_MAGIC, 2, eh::OUTER_UNWIND, 1, eh::OUTER_TRY, 0, 0]);
    w(eh::MID_UNWIND, &[u32::MAX, l("destructor")]);
    w(eh::MID_INFO, &[EH_MAGIC, 1, eh::MID_UNWIND, 0, 0, 0, 0]);
    w(eh::INNER_UNWIND, &[u32::MAX, 0, u32::MAX, 0]);
    w(eh::INNER_INFO, &[EH_MAGIC, 2, eh::INNER_UNWIND, 1, eh::INNER_TRY, 0, 0]);
    w(eh::RESULT, &[1234]);
    // Run msvcr70's DLL initialization on the test thread.
    let (base, entry) = {
        let loader = p.env.process.loader.read().unwrap();
        let m = loader.module_by_name("msvcr70.dll").unwrap();
        (m.base, m.entry)
    };
    let runtime = p.runtime.clone();
    let ok = runner::with_thread(&runtime, &mut p.env.cpu, |cpu| unsafe { call_guest(cpu, entry, &[base, 1, 1]) });
    assert_eq!(ok, Ok(1), "msvcr70 initialization");
    Some(p)
}

/// Sets what the outer and inner frames' catch clauses catch.
fn set_handlers(p: &Program, outer: u32, inner: u32, rethrow: bool) {
    let mem = &p.env.process.mem;
    let set = |try_map: u32, handler: u32, caught: u32, funclet: u32| {
        for (i, v) in [0, caught, 0, funclet].into_iter().enumerate() {
            mem.write_u32(handler + 4 * i as u32, v).unwrap();
        }
        for (i, v) in [0, 0, 1, 1, handler].into_iter().enumerate() {
            mem.write_u32(try_map + 4 * i as u32, v).unwrap();
        }
    };
    set(eh::OUTER_TRY, eh::OUTER_HANDLER, outer, p.labels["catch_outer"]);
    set(eh::INNER_TRY, eh::INNER_HANDLER, inner, p.labels["catch_inner"]);
    mem.write_u32(eh::INNER_RETHROWS, u32::from(rethrow)).unwrap();
    for addr in [eh::CAUGHT_OUTER, eh::CAUGHT_INNER, eh::DESTRUCTED, eh::MARK] {
        mem.write_u32(addr, 0).unwrap();
    }
}

fn counters(p: &Program) -> (u32, u32, u32, u32) {
    let r = |a: u32| p.env.process.mem.read_u32(a).unwrap();
    (r(eh::CAUGHT_OUTER), r(eh::CAUGHT_INNER), r(eh::DESTRUCTED), r(eh::MARK))
}

#[test]
fn msvcr70_throw_is_caught_by_type_with_destructors_unwound() {
    let Some(mut p) = cxx_program() else { return };
    let head = p.chain_head();
    // The inner catch(float) does not match an int: the exception passes
    // mid's destructor and lands in outer's catch(int).
    set_handlers(&p, eh::CATCH_INT, eh::CATCH_FLOAT, false);
    assert_eq!(p.call("outer", &[]), Ok(1234));
    assert_eq!(counters(&p), (1, 0, 1, 0), "(outer caught, inner caught, destructed, mark)");
    assert_eq!(p.chain_head(), head);
    // catch(...) in the inner frame takes it; nothing unwinds past it.
    set_handlers(&p, eh::CATCH_INT, eh::CATCH_ALL, false);
    assert_eq!(p.call("outer", &[]), Ok(1234));
    assert_eq!(counters(&p), (0, 1, 0, 0));
    assert_eq!(p.chain_head(), head);
}

#[test]
fn msvcr70_rethrow_from_a_catch_block_reaches_the_outer_frame() {
    let Some(mut p) = cxx_program() else { return };
    let head = p.chain_head();
    set_handlers(&p, eh::CATCH_ALL, eh::CATCH_INT, true);
    assert_eq!(p.call("outer", &[]), Ok(1234));
    assert_eq!(counters(&p), (1, 1, 1, 0));
    assert_eq!(p.chain_head(), head);
    // Repeated throws on the same thread keep working.
    for _ in 0..3 {
        set_handlers(&p, eh::CATCH_INT, eh::CATCH_INT, true);
        assert_eq!(p.call("outer", &[]), Ok(1234));
        assert_eq!(counters(&p), (1, 1, 1, 0));
    }
    assert_eq!(p.chain_head(), head);
}

/// Guest threads run on host threads of their own; a thread's exit code
/// comes from its entry's return value or from `ExitThread` deep inside it,
/// and waiting on its handle joins it.
#[test]
fn guest_threads_run_and_report_their_exit_codes() {
    const THREAD_IMPORTS: &[(&str, &str)] = &[
        ("KERNEL32.dll", "CreateThread"),
        ("KERNEL32.dll", "WaitForSingleObject"),
        ("KERNEL32.dll", "GetExitCodeThread"),
        ("KERNEL32.dll", "ExitThread"),
        ("KERNEL32.dll", "CloseHandle"),
    ];
    let mut p = Program::build(THREAD_IMPORTS, &["run", "returns", "exits"], &[], |s| {
        // run(entry, parameter): start a thread, wait for it, return its code.
        s.here("run")?;
        s.a.push(ebx)?;
        s.a.push(0)?;
        s.a.mov(eax, esp)?;
        s.a.push(eax)?;
        s.a.push(0)?;
        // Stack: flags, &code, code, ebx, return address, entry, parameter.
        s.a.push(dword_ptr(esp + 24))?;
        s.a.push(dword_ptr(esp + 24))?;
        s.a.push(0)?;
        s.a.push(0)?;
        s.a.call(dword_ptr(iat_slot(0)))?;
        s.a.mov(ebx, eax)?;
        s.a.push(-1)?;
        s.a.push(ebx)?;
        s.a.call(dword_ptr(iat_slot(1)))?;
        s.a.mov(eax, esp)?;
        s.a.push(eax)?;
        s.a.push(ebx)?;
        s.a.call(dword_ptr(iat_slot(2)))?;
        s.a.push(ebx)?;
        s.a.call(dword_ptr(iat_slot(4)))?;
        s.a.pop(eax)?;
        s.a.pop(ebx)?;
        s.a.ret()?;
        // returns(parameter) = parameter * 2
        s.here("returns")?;
        s.a.mov(eax, dword_ptr(esp + 4))?;
        s.a.add(eax, eax)?;
        s.a.ret_1(4)?;
        // exits(parameter): ExitThread(parameter + 1) from a nested call.
        s.here("exits")?;
        let deeper = s.label("deeper");
        s.a.push(dword_ptr(esp + 4))?;
        s.a.call(deeper)?;
        s.a.mov(dword_ptr(DATA + MARK), 0xBAD9u32)?;
        s.a.ret_1(4)?;
        s.here("deeper")?;
        s.a.mov(eax, dword_ptr(esp + 4))?;
        s.a.inc(eax)?;
        s.a.push(eax)?;
        s.a.call(dword_ptr(iat_slot(3)))?;
        s.a.int3()
    });
    let (returns, exits) = (p.labels["returns"], p.labels["exits"]);
    assert_eq!(p.call("run", &[returns, 21]), Ok(42));
    assert_eq!(p.call("run", &[exits, 76]), Ok(77));
    assert_eq!(p.data(MARK), 0);
}

/// `pop eax; pop ecx; xchg [esp], eax; jmp eax`: a jump to a function with
/// the return address moved up the stack is a tail call, not a non-local
/// transfer (msvcr70 has such a thunk).
#[test]
fn jump_with_moved_return_address_is_a_tail_call() {
    let mut p = Program::build(KERNEL32_IMPORTS, &["caller"], &[], |s| {
        s.here("caller")?;
        s.a.push(3)?;
        let target = s.addr("target");
        s.a.push(target as i32)?;
        s.a.push(0x1234)?;
        let thunk = s.label("thunk");
        s.a.call(thunk)?;
        s.a.add(esp, 4)?;
        s.a.add(eax, 1)?;
        s.a.ret()?;
        s.here("thunk")?;
        s.a.pop(eax)?;
        s.a.pop(ecx)?;
        s.a.xchg(dword_ptr(esp), eax)?;
        s.a.jmp(eax)?;
        s.here("target")?;
        s.a.mov(eax, ecx)?;
        s.a.add(eax, dword_ptr(esp + 4))?;
        s.a.ret()
    });
    assert_eq!(p.call("caller", &[]), Ok(0x1234 + 3 + 1));
}

const WNDPROC_IMPORTS: &[(&str, &str)] = &[
    ("KERNEL32.dll", "RaiseException"),
    ("KERNEL32.dll", "RtlUnwind"),
    ("KERNEL32.dll", "ExitThread"),
    ("USER32.dll", "CallWindowProcA"),
];

/// `via_import` hands `proc_label` to `CallWindowProcA(proc, 1, 2, 3, 4)`
/// and marks `MARK` if the import returns.
fn call_through_import(s: &mut Asm, proc_label: &'static str) -> Result<(), IcedError> {
    s.here("via_import")?;
    for arg in [4, 3, 2, 1] {
        s.a.push(arg)?;
    }
    let proc_ = s.addr(proc_label);
    s.a.push(proc_ as i32)?;
    s.a.call(dword_ptr(iat_slot(3)))?;
    s.a.mov(at(MARK), 0xBAD4u32)?;
    s.a.ret()
}

/// A window procedure called by a USER32 import runs as lifted code
/// through the runtime's guest invoker.
#[test]
fn window_procedure_called_by_an_import_runs_lifted_code() {
    let mut p = Program::build(WNDPROC_IMPORTS, &["via_import"], &[], |s| {
        call_through_import(s, "wndproc")?;
        s.here("wndproc")?;
        s.a.mov(eax, dword_ptr(esp + 4))?;
        s.a.add(eax, dword_ptr(esp + 8))?;
        s.a.add(eax, dword_ptr(esp + 12))?;
        s.a.add(eax, dword_ptr(esp + 16))?;
        s.a.inc(at(SEARCHED))?;
        s.a.ret_1(16)
    });
    assert_eq!(p.call("via_import", &[]), Ok(10));
    assert_eq!(p.data(SEARCHED), 1);
    assert_eq!(p.data(MARK), 0xBAD4, "the import returned to its caller");
}

/// An exception raised in a window procedure and caught outside the
/// import that called it: the import returns at once and the catch
/// continuation runs, without the code after the import call.
#[test]
fn exception_from_a_window_procedure_leaves_the_calling_import() {
    let mut p = Program::build(WNDPROC_IMPORTS, &["frame"], &[], |s| {
        frame_function(s, "frame", "handler", "via_import", "cont", 42, (SAVED_ESP, SAVED_EBP), true)?;
        catching_handler(s, "handler", "cont", (SAVED_ESP, SAVED_EBP))?;
        call_through_import(s, "raiser")?;
        raiser(s)
    });
    let head = p.chain_head();
    assert_eq!(p.call("frame", &[]), Ok(42));
    assert_eq!(p.data(MARK), 0, "code after the import or the raise ran");
    assert_eq!(p.data(CODE), 0xE000_1234);
    assert_eq!(p.chain_head(), head);
}

/// Code written to memory at run time (as XIII.exe unpacks its disc check)
/// is analyzed and lifted when first called, together with the functions
/// it reaches.
#[test]
fn code_written_at_run_time_is_lifted_on_first_call() {
    const BLOB: u32 = DATA + 0x1000;
    let mut p = Program::build(KERNEL32_IMPORTS, &["call_blob"], &[], |s| {
        s.here("call_blob")?;
        s.a.push(dword_ptr(esp + 4))?;
        s.a.mov(eax, at(ADDRESS))?;
        s.a.call(eax)?;
        s.a.ret()
    });
    // blob(x) = helper(x * 3), helper(y) = y + 1, both stdcall.
    let (code, labels) = assemble(BLOB, |s| {
        s.here("blob")?;
        s.a.mov(eax, dword_ptr(esp + 4))?;
        s.a.imul_3(eax, eax, 3)?;
        s.a.push(eax)?;
        let helper = s.label("helper");
        s.a.call(helper)?;
        s.a.ret_1(4)?;
        s.here("helper")?;
        s.a.mov(eax, dword_ptr(esp + 4))?;
        s.a.inc(eax)?;
        s.a.ret_1(4)
    });
    let mem = &p.env.process.mem;
    mem.write_bytes(BLOB, &code).unwrap();
    mem.write_u32(DATA + ADDRESS, labels["blob"]).unwrap();
    assert!(p.runtime.code.lookup(labels["blob"]).is_none());
    assert_eq!(p.call("call_blob", &[5]), Ok(16));
    assert!(p.runtime.code.lookup(labels["helper"]).is_some(), "callees are lifted with the entry");
    assert_eq!(p.call("call_blob", &[7]), Ok(22));
}
