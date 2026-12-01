//! x86-32 to host translation of guest functions through Cranelift.
//!
//! One guest function (its bytes, entry address and basic blocks) becomes
//! one host function with the ABI described in [`crate::cpu`]. Translation is
//! generic over [`cranelift_module::Module`], so the same code can feed the
//! in-process JIT ([`JitLifter`]) or an object file for an on-disk cache.
//!
//! Calls leave the translated function through symbols: direct calls to a
//! known guest function call the symbol the [`Resolver`] names, everything
//! else goes through the runtime helpers listed in [`helpers`].

mod cfg;
pub mod helpers;
mod simd;
pub mod survey;
mod translate;
mod x87;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::panic::AssertUnwindSafe;

use anyhow::{Context as _, Result, anyhow};
use cranelift_codegen::Context;
use cranelift_codegen::ir::{AbiParam, InstBuilder, Signature, UserFuncName, types};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{FuncId, Linkage, Module};

use crate::cpu::GuestFn;

/// A basic block of guest code: `[start, end)` in guest addresses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Block {
    pub start: u32,
    pub end: u32,
}

/// A guest function: its entry point and its blocks, sorted by `start`.
#[derive(Clone, Debug, Default)]
pub struct Function {
    pub entry: u32,
    pub blocks: Vec<Block>,
}

/// Maps guest addresses to the host symbols that implement them.
pub trait Resolver {
    /// Symbol of the host function for the guest function entered at `guest`.
    /// `None` sends calls to that address through the dispatch helper.
    fn function_symbol(&self, guest: u32) -> Option<String>;

    /// Symbol to call for an indirect `call`/`jmp` through the 4-byte slot at
    /// guest address `slot`, when the slot's content is fixed (an import
    /// address table entry). `None` loads the slot and dispatches at run time.
    fn import_symbol(&self, slot: u32) -> Option<String> {
        let _ = slot;
        None
    }

    /// The function entered at `entry` hands flags back to its callers:
    /// its `ret` must store EFLAGS. Calling conventions make flags dead
    /// across calls, but hand-written code (the CRT's math helpers, for
    /// example) returns results in flags; see [`flag_returning_call_targets`].
    fn returns_flags(&self, entry: u32) -> bool {
        let _ = entry;
        false
    }
}

/// A resolver backed by maps.
#[derive(Default)]
pub struct MapResolver {
    pub functions: HashMap<u32, String>,
    pub imports: HashMap<u32, String>,
    /// Entry points of functions that return flags.
    pub flag_returning: HashSet<u32>,
}

impl Resolver for MapResolver {
    fn function_symbol(&self, guest: u32) -> Option<String> {
        self.functions.get(&guest).cloned()
    }

    fn import_symbol(&self, slot: u32) -> Option<String> {
        self.imports.get(&slot).cloned()
    }

    fn returns_flags(&self, entry: u32) -> bool {
        self.flag_returning.contains(&entry)
    }
}

/// Targets of the direct calls in `input` after which some flag is read
/// before being written: those callees return flags (see
/// [`Resolver::returns_flags`]).
pub fn flag_returning_call_targets(input: &LiftInput) -> Result<Vec<u32>> {
    let cfg = cfg::Cfg::build(input, false)?;
    let mut targets: Vec<u32> = cfg
        .insns
        .iter()
        .filter(|i| {
            i.ins.flow_control() == iced_x86::FlowControl::Call
                && i.ins.op_kind(0) == iced_x86::OpKind::NearBranch32
                && i.live_after != 0
        })
        .map(|i| i.ins.near_branch32())
        .collect();
    targets.sort_unstable();
    targets.dedup();
    Ok(targets)
}

/// Conventional symbol name of the recompiled function entered at `guest`.
pub fn guest_symbol(guest: u32) -> String {
    format!("guest_{guest:08x}")
}

/// Everything the lifter needs to translate one function.
pub struct LiftInput<'a> {
    pub function: &'a Function,
    /// Guest bytes; `code[0]` lives at guest address `code_base`.
    pub code: &'a [u8],
    pub code_base: u32,
    /// Switch jump tables: address of the indirect `jmp` to the targets of
    /// its table, in table order (entry `i` is the target for index `i`).
    pub switch_tables: &'a HashMap<u32, Vec<u32>>,
    /// Block starts where the runtime may ask the function to continue
    /// after a non-local transfer into its frame (C++ catch continuations:
    /// addresses the code takes). Addresses that are not instruction starts
    /// of the function are ignored.
    pub resume_points: &'a [u32],
}

/// What happened while translating one function.
#[derive(Clone, Debug, Default)]
pub struct LiftReport {
    /// Guest instructions translated (including trapped ones).
    pub instructions: usize,
    /// Host basic blocks created for guest basic blocks.
    pub blocks: usize,
    /// Address and mnemonic of every instruction lifted as a call to the
    /// `unimplemented_instruction` helper.
    pub unimplemented: Vec<(u32, String)>,
    /// Addresses where decoding failed; execution there calls the same helper.
    pub invalid: Vec<u32>,
}

impl LiftReport {
    pub fn is_clean(&self) -> bool {
        self.unimplemented.is_empty() && self.invalid.is_empty()
    }
}

/// Signature of every recompiled function: `extern "C" fn(cpu: *mut Cpu)`.
pub fn guest_signature<M: Module>(module: &M) -> Signature {
    let mut sig = module.make_signature();
    sig.params.push(AbiParam::new(module.target_config().pointer_type()));
    sig
}

/// Translates `input` into `ctx.func`. The caller defines it in the module.
pub fn translate<M: Module>(
    module: &mut M,
    ctx: &mut Context,
    fctx: &mut FunctionBuilderContext,
    input: &LiftInput,
    resolver: &dyn Resolver,
) -> Result<LiftReport> {
    let returns_flags = resolver.returns_flags(input.function.entry);
    let cfg = cfg::Cfg::build(input, returns_flags)?;
    ctx.func.signature = guest_signature(module);
    translate::translate(module, &mut ctx.func, fctx, &cfg, input, resolver)
}

/// A function produced by [`lift_into`].
#[derive(Clone, Debug)]
pub struct Lifted {
    pub id: FuncId,
    pub report: LiftReport,
    /// Bytes of host machine code.
    pub code_size: u32,
    pub meta: CodeMeta,
}

/// Where a register saved by a function's prologue lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SavedReg {
    /// Hardware register number.
    pub reg: u8,
    /// True for a floating-point/vector register.
    pub float: bool,
    /// Byte offset of the slot from the frame pointer.
    pub fp_offset: i32,
}

/// How to leave a function's host frame from the middle of its body,
/// derived from Cranelift's unwind information.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FrameInfo {
    /// The function sets up a frame record (saved FP and LR at `[fp]`).
    /// Without one, the return address is still in the link register.
    pub has_frame: bool,
    /// Callee-saved registers the prologue stores, with their slots.
    pub saved: Vec<SavedReg>,
}

/// Facts about the machine code of one lifted function.
#[derive(Clone, Debug, Default)]
pub struct CodeMeta {
    /// `(host code offset, guest address)` of each run of host code
    /// translated from one guest instruction, sorted by offset.
    pub srclocs: Vec<(u32, u32)>,
    pub frame: FrameInfo,
}

impl CodeMeta {
    /// Guest instruction the host code at `offset` belongs to.
    pub fn guest_address(&self, offset: u32) -> Option<u32> {
        let i = self.srclocs.partition_point(|&(start, _)| start <= offset);
        i.checked_sub(1).map(|i| self.srclocs[i].1)
    }

    fn from_compiled(ctx: &Context) -> CodeMeta {
        use cranelift_codegen::isa::unwind::UnwindInst;
        let Some(code) = ctx.compiled_code() else { return CodeMeta::default() };
        let base = ctx.func.params.base_srcloc();
        let mut srclocs: Vec<(u32, u32)> = code
            .buffer
            .get_srclocs_sorted()
            .iter()
            .map(|s| {
                let loc = if s.loc.is_rel() { s.loc.as_rel().expand(base) } else { s.loc.as_abs() };
                (s.start, loc.bits())
            })
            .filter(|&(_, eip)| eip != u32::MAX)
            .collect();
        srclocs.dedup_by_key(|s| s.1);
        let mut frame = FrameInfo::default();
        let mut clobbers_below_fp = 0;
        for (_, inst) in code.buffer.unwind_info() {
            match inst {
                UnwindInst::DefineNewFrame { offset_downward_to_clobbers, .. } => {
                    frame.has_frame = true;
                    clobbers_below_fp = *offset_downward_to_clobbers;
                }
                UnwindInst::SaveReg { clobber_offset, reg } => frame.saved.push(SavedReg {
                    reg: reg.hw_enc(),
                    float: reg.class() != cranelift_codegen::RegClass::Int,
                    fp_offset: *clobber_offset as i32 - clobbers_below_fp as i32,
                }),
                _ => {}
            }
        }
        CodeMeta { srclocs, frame }
    }
}

/// Declares `name` as an exported function of `module`, translates `input`
/// and defines the function body.
#[allow(dead_code, reason = "entry point for object-file output, not wired yet")]
pub fn lift_into<M: Module>(
    module: &mut M,
    ctx: &mut Context,
    fctx: &mut FunctionBuilderContext,
    input: &LiftInput,
    resolver: &dyn Resolver,
    name: &str,
) -> Result<Lifted> {
    let sig = guest_signature(module);
    let id = module.declare_function(name, Linkage::Export, &sig)?;
    let (report, code_size, meta) = define_lifted(module, ctx, fctx, id, input, resolver)?;
    Ok(Lifted { id, report, code_size, meta })
}

/// Translates `input` and defines it as the body of the declared function
/// `id`. Returns the report, the size of the machine code and its metadata.
pub fn define_lifted<M: Module>(
    module: &mut M,
    ctx: &mut Context,
    fctx: &mut FunctionBuilderContext,
    id: FuncId,
    input: &LiftInput,
    resolver: &dyn Resolver,
) -> Result<(LiftReport, u32, CodeMeta)> {
    module.clear_context(ctx);
    ctx.func.name = UserFuncName::user(0, id.as_u32());
    let report = translate(module, ctx, fctx, input, resolver)?;
    module
        .define_function(id, ctx)
        .map_err(|e| anyhow!("{:#x}: {e:?}", input.function.entry))?;
    let code_size = ctx.compiled_code().map_or(0, |c| c.code_info().total_size);
    let meta = CodeMeta::from_compiled(ctx);
    module.clear_context(ctx);
    Ok((report, code_size, meta))
}

/// Defines `id` as a function that reports guest address `entry` to the
/// `unimplemented_instruction` helper and returns.
pub fn define_stub<M: Module>(
    module: &mut M,
    ctx: &mut Context,
    fctx: &mut FunctionBuilderContext,
    id: FuncId,
    entry: u32,
) -> Result<()> {
    module.clear_context(ctx);
    ctx.func.signature = guest_signature(module);
    ctx.func.name = UserFuncName::user(0, id.as_u32());
    let ptr = module.target_config().pointer_type();
    let mut sig = module.make_signature();
    sig.params.push(AbiParam::new(ptr));
    sig.params.push(AbiParam::new(types::I32));
    let helper = module.declare_function(helpers::UNIMPLEMENTED.name, Linkage::Import, &sig)?;
    let mut b = FunctionBuilder::new(&mut ctx.func, fctx);
    let block = b.create_block();
    b.append_block_params_for_function_params(block);
    b.switch_to_block(block);
    let cpu = b.block_params(block)[0];
    let f = module.declare_func_in_func(helper, b.func);
    let eip = b.ins().iconst(types::I32, i64::from(entry as i32));
    b.ins().call(f, &[cpu, eip]);
    b.ins().return_(&[]);
    b.seal_all_blocks();
    b.finalize(module.target_config());
    module.define_function(id, ctx).map_err(|e| anyhow!("stub {entry:#x}: {e:?}"))?;
    module.clear_context(ctx);
    Ok(())
}

/// Cranelift flags used for host code.
pub const OPT_FLAGS: &[(&str, &str)] = &[("opt_level", "speed")];

/// How to build a [`JitLifter`].
#[derive(Default)]
pub struct JitOptions<'a> {
    /// Symbols that replace or add to the default helpers.
    pub symbols: &'a [(&'a str, *const u8)],
    /// Resolves symbols neither defined in this JIT nor listed in
    /// `symbols` when the JIT is finalized.
    pub lookup: Option<Box<dyn Fn(&str) -> Option<*const u8> + Send>>,
    /// Size of one contiguous code reservation, so that direct calls between
    /// the functions of this JIT stay in branch range; `None` lets the JIT
    /// map memory as it goes.
    pub arena: Option<usize>,
    /// Run Cranelift's IR verifier on every function.
    pub verify: bool,
}

/// Lifts guest functions into executable memory of this process.
pub struct JitLifter {
    module: JITModule,
    ctx: Context,
    fctx: FunctionBuilderContext,
}

impl JitLifter {
    /// A JIT whose helper symbols are the defaults of [`helpers`].
    pub fn new() -> Result<Self> {
        Self::with_symbols(&[])
    }

    /// A JIT with the default helpers, where `overrides` replace or add
    /// symbols (for example the runtime's own dispatch).
    pub fn with_symbols(overrides: &[(&str, *const u8)]) -> Result<Self> {
        Self::with_options(JitOptions { symbols: overrides, verify: true, ..JitOptions::default() })
    }

    pub fn with_options(options: JitOptions) -> Result<Self> {
        let mut flags: Vec<(&str, &str)> = OPT_FLAGS.to_vec();
        if !options.verify {
            flags.push(("enable_verifier", "false"));
        }
        let mut builder = JITBuilder::with_flags(&flags, cranelift_module::default_libcall_names())
            .context("creating the JIT")?;
        for (name, ptr) in helpers::default_symbols() {
            builder.symbol(name, ptr);
        }
        for &(name, ptr) in options.symbols {
            builder.symbol(name, ptr);
        }
        if let Some(lookup) = options.lookup {
            builder.symbol_lookup_fn(lookup);
        }
        if let Some(size) = options.arena {
            let arena = cranelift_jit::ArenaMemoryProvider::new_with_size(size)
                .map_err(|e| anyhow!("reserving {size:#x} bytes of JIT memory: {e}"))?;
            builder.memory_provider(Box::new(arena));
        }
        let module = JITModule::new(builder);
        let ctx = module.make_context();
        Ok(JitLifter { module, ctx, fctx: FunctionBuilderContext::new() })
    }

    /// Declares `name` as a function this JIT will define, so that calls
    /// to it from functions lifted here are direct.
    pub fn declare(&mut self, name: &str) -> Result<FuncId> {
        let sig = guest_signature(&self.module);
        Ok(self.module.declare_function(name, Linkage::Export, &sig)?)
    }

    /// Address of a function defined in this JIT, before or after
    /// [`Self::finalize`]. The code is only runnable after it.
    pub fn address(&self, id: FuncId) -> *const u8 {
        self.module.get_address(&cranelift_module::ModuleRelocTarget::user(0, id.as_u32()))
    }

    /// Translates and compiles one function under `name`.
    ///
    /// If translation fails, `name` still gets a body (a call to the
    /// `unimplemented_instruction` helper with the entry address) so that
    /// functions referring to it can be finalized, and the error is returned.
    pub fn lift(&mut self, input: &LiftInput, resolver: &dyn Resolver, name: &str) -> Result<Lifted> {
        let sig = guest_signature(&self.module);
        let id = self.module.declare_function(name, Linkage::Export, &sig)?;
        let (module, ctx, fctx) = (&mut self.module, &mut self.ctx, &mut self.fctx);
        let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| {
            define_lifted(module, ctx, fctx, id, input, resolver)
        }));
        let error = match outcome {
            Ok(Ok((report, code_size, meta))) => return Ok(Lifted { id, report, code_size, meta }),
            Ok(Err(e)) => e,
            Err(panic) => {
                let message = panic
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_default();
                anyhow!("{name}: translation panicked: {message}")
            }
        };
        // A failed translation can leave the builder context half used.
        self.fctx = FunctionBuilderContext::new();
        define_stub(&mut self.module, &mut self.ctx, &mut self.fctx, id, input.function.entry)?;
        Err(error)
    }

    /// Makes every function lifted so far callable. Symbols referenced but
    /// not defined are resolved here, so define all callees first.
    pub fn finalize(&mut self) -> Result<()> {
        self.module.finalize_definitions().map_err(|e| anyhow!("{e:?}"))
    }

    /// Host entry point of a finalized function.
    #[allow(dead_code, reason = "used by the runtime once it is wired to the lifter")]
    pub fn function(&self, id: FuncId) -> GuestFn {
        let ptr = self.module.get_finalized_function(id);
        // SAFETY: every function in this module was declared with the
        // guest signature, which is `extern "C" fn(*mut Cpu)`.
        unsafe { std::mem::transmute::<*const u8, GuestFn>(ptr) }
    }
}
