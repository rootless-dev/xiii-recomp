//! Translation of decoded guest instructions into Cranelift IR.
//!
//! Guest registers and arithmetic flags live in Cranelift variables while a
//! function runs. They are written to the `Cpu` before anything that can
//! observe them (calls, returns, helpers) and read back afterwards. Flags
//! are only computed where the liveness pass in [`super::cfg`] says a later
//! instruction may read them, and conditions that directly follow a
//! comparison are evaluated from its operands.

use std::collections::HashMap;
use std::mem::offset_of;

use anyhow::{Result, anyhow};
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::types::{F64, I8, I16, I32, I64};
use cranelift_codegen::ir::{
    self, AbiParam, AtomicRmwOp, Block, FuncRef, InstBuilder, JumpTableData, MemFlagsData, Type, Value,
};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Switch, Variable};
use cranelift_module::{Linkage, Module};
use iced_x86::{Code, ConditionCode, Instruction, Mnemonic, OpKind, Register};

use super::cfg::{self, AF, ALL, CF, Cfg, OF, PF, SF, ZF};
use super::helpers::{self, Helper};
use super::{LiftInput, LiftReport, Resolver, guest_signature};
use crate::cpu::{Cpu, EAX, EBP, EBX, ECX, EDI, EDX, ESI, ESP};

pub(super) const OFF_REGS: i32 = offset_of!(Cpu, regs) as i32;
pub(super) const OFF_EFLAGS: i32 = offset_of!(Cpu, eflags) as i32;
pub(super) const OFF_FS_BASE: i32 = offset_of!(Cpu, fs_base) as i32;
pub(super) const OFF_MEM_BASE: i32 = offset_of!(Cpu, mem_base) as i32;
pub(super) const OFF_FPU: i32 = offset_of!(Cpu, fpu) as i32;
pub(super) const OFF_FPU_TOP: i32 = offset_of!(Cpu, fpu_top) as i32;
pub(super) const OFF_FPU_CONTROL: i32 = offset_of!(Cpu, fpu_control) as i32;
pub(super) const OFF_FPU_STATUS: i32 = offset_of!(Cpu, fpu_status) as i32;
pub(super) const OFF_FPU_TAGS: i32 = offset_of!(Cpu, fpu_tags) as i32;
pub(super) const OFF_MXCSR: i32 = offset_of!(Cpu, mxcsr) as i32;
pub(super) const OFF_MM: i32 = offset_of!(Cpu, mm) as i32;
pub(super) const OFF_XMM: i32 = offset_of!(Cpu, xmm) as i32;
pub(super) const OFF_RET_ADDR: i32 = offset_of!(Cpu, ret_addr) as i32;
pub(super) const OFF_RET_SLOT: i32 = offset_of!(Cpu, ret_slot) as i32;
pub(super) const OFF_RESUME_EIP: i32 = offset_of!(Cpu, resume_eip) as i32;

/// Arithmetic flags with their EFLAGS bit positions.
const FLAG_BITS: [(u8, u32); 6] = [(CF, 0), (PF, 2), (AF, 4), (ZF, 6), (SF, 7), (OF, 11)];
const EFLAGS_ARITH: u32 = 0x8d5;
const EFLAGS_DF: u32 = 1 << 10;

fn flag_index(f: u8) -> usize {
    FLAG_BITS.iter().position(|&(m, _)| m == f).expect("single arithmetic flag")
}

/// Accesses to the `Cpu` structure: aligned and never faulting.
pub(super) fn cpu_flags() -> MemFlagsData {
    MemFlagsData::trusted()
}

/// Accesses to guest memory: possibly unaligned; a bad address faults.
pub(super) fn guest_flags() -> MemFlagsData {
    MemFlagsData::new()
}

/// Where an operand lives.
#[derive(Clone, Copy)]
pub(super) enum Loc {
    Reg(Register),
    /// Guest address.
    Mem(Value),
    Imm(u64),
}

/// The last flag-setting operation of the current block, kept so that a
/// following condition can compare its operands directly.
#[derive(Clone, Copy)]
enum FlagSrc {
    /// `cmp`/`sub`: flags of `a - b`.
    Sub { a: Value, b: Value, res: Value },
    /// Logic operations: CF = OF = 0.
    Logic { res: Value },
    /// Only ZF and SF are known to come from `res`.
    Res { res: Value },
}

/// x87 state held in variables; see [`super::x87`].
pub(super) struct Fpu {
    /// `st[k]` is physical register `(base + k) & 7`.
    pub st: [Variable; 8],
    pub base: Variable,
    /// Tag bits by relative slot: bit `k` set when `st[k]` is in use.
    pub tags: Variable,
    /// Status word without the TOP field.
    pub sw: Variable,
    /// Pushes minus pops since `base` was last set: ST(i) is
    /// `st[(delta + i) & 7]`. Known statically inside a block and zero at
    /// every block boundary.
    pub delta: i32,
}

pub(super) struct Tr<'a, M: Module> {
    pub module: &'a mut M,
    pub b: FunctionBuilder<'a>,
    resolver: &'a dyn Resolver,
    switch_tables: &'a HashMap<u32, Vec<u32>>,
    cfg: &'a Cfg,
    pub report: LiftReport,
    error: Option<anyhow::Error>,
    pub cpu: Value,
    mem: Value,
    regs: [Variable; 8],
    flags: [Variable; 6],
    pub fpu: Option<Fpu>,
    helper_refs: HashMap<&'static str, FuncRef>,
    symbol_refs: HashMap<String, FuncRef>,
    blocks: Vec<Block>,
    last: Option<FlagSrc>,
    /// The current host block has its terminator.
    pub done: bool,
    /// Address of the instruction being translated and of the next one.
    pub eip: u32,
    pub next_eip: u32,
    /// Flags the current instruction must produce.
    pub need: u8,
    live_after: u8,
    /// Guest ESP at function entry (the address of its return address).
    entry_esp: Value,
    /// Guest entry address of the function.
    function_entry: u32,
    /// Resume points that start a block of this function, sorted.
    resume_points: Vec<u32>,
    /// Host block that reloads the guest state and continues at
    /// `cpu.resume_eip`; created on first use.
    resume_block: Option<Block>,
}

pub(super) fn translate<M: Module>(
    module: &mut M,
    func: &mut ir::Function,
    fctx: &mut FunctionBuilderContext,
    cfg: &Cfg,
    input: &LiftInput,
    resolver: &dyn Resolver,
) -> Result<LiftReport> {
    let frontend_config = module.target_config();
    if frontend_config.pointer_type() != I64 {
        return Err(anyhow!("the lifter needs a 64-bit host"));
    }
    let mut b = FunctionBuilder::new(func, fctx);
    let regs = std::array::from_fn(|_| b.declare_var(I32));
    let flags = std::array::from_fn(|_| b.declare_var(I8));
    let fpu = cfg.uses_fpu.then(|| Fpu {
        st: std::array::from_fn(|_| b.declare_var(F64)),
        base: b.declare_var(I32),
        tags: b.declare_var(I8),
        sw: b.declare_var(I32),
        delta: 0,
    });
    let entry = b.create_block();
    b.append_block_params_for_function_params(entry);
    b.switch_to_block(entry);
    let cpu = b.block_params(entry)[0];
    let mem = b.ins().load(I64, cpu_flags(), cpu, OFF_MEM_BASE);
    let blocks = cfg.blocks.iter().map(|_| b.create_block()).collect();
    let mut resume_points: Vec<u32> =
        input.resume_points.iter().copied().filter(|p| cfg.block_at.contains_key(p)).collect();
    resume_points.sort_unstable();
    resume_points.dedup();
    let entry_esp = b.ins().load(I32, cpu_flags(), cpu, OFF_REGS + 4 * ESP as i32);
    let mut tr = Tr {
        module,
        b,
        resolver,
        switch_tables: input.switch_tables,
        cfg,
        report: LiftReport::default(),
        error: None,
        cpu,
        mem,
        regs,
        flags,
        fpu,
        helper_refs: HashMap::new(),
        symbol_refs: HashMap::new(),
        blocks,
        last: None,
        done: false,
        eip: input.function.entry,
        next_eip: input.function.entry,
        need: 0,
        live_after: 0,
        entry_esp,
        function_entry: input.function.entry,
        resume_points,
        resume_block: None,
    };
    tr.run();
    let Tr { b, report, error, .. } = tr;
    b.finalize(frontend_config);
    match error {
        Some(e) => Err(e),
        None => Ok(report),
    }
}

impl<'a, M: Module> Tr<'a, M> {
    fn run(&mut self) {
        let cfg = self.cfg;
        // Entry: load the guest state into variables.
        for f in FLAG_BITS.map(|(f, _)| f) {
            let v = self.b.ins().iconst(I8, 0);
            self.b.def_var(self.flags[flag_index(f)], v);
        }
        self.load_regs();
        self.load_flags(cfg.blocks[cfg.entry_block].live_in);
        self.fpu_load();
        let first = self.blocks[cfg.entry_block];
        self.b.ins().jump(first, &[]);

        for (bi, gb) in cfg.blocks.iter().enumerate() {
            self.b.switch_to_block(self.blocks[bi]);
            self.done = false;
            self.last = None;
            if let Some(fpu) = &mut self.fpu {
                fpu.delta = 0;
            }
            self.report.blocks += 1;
            for i in gb.first..gb.end {
                if self.done {
                    break;
                }
                self.insn(&cfg.insns[i]);
            }
            if !self.done {
                let next = cfg.insns[gb.end - 1].ins.next_ip32();
                self.goto(next);
            }
        }
        self.emit_resume_block();
        self.b.seal_all_blocks();
    }

    fn insn(&mut self, insn: &cfg::Insn) {
        let ins = &insn.ins;
        self.eip = ins.ip32();
        self.next_eip = ins.next_ip32();
        // Host code is tagged with the guest instruction it came from, so
        // that a host fault can be traced back to a guest address.
        self.b.set_srcloc(ir::SourceLoc::new(self.eip));
        self.live_after = insn.live_after;
        self.need = insn.defs & insn.live_after;
        self.report.instructions += 1;
        if insn.defs != 0 {
            self.last = None;
        }
        if ins.code() == Code::INVALID {
            self.report.invalid.push(self.eip);
            self.sync_out(ALL);
            let eip = self.k(I32, self.eip.into());
            self.call_helper(helpers::UNIMPLEMENTED, &[self.cpu, eip]);
            self.exit();
            return;
        }
        if !(self.operands_supported(ins) && self.emit(ins)) {
            self.unimplemented(ins);
        }
    }

    /// Calls the `unimplemented_instruction` helper with all state synced.
    pub fn unimplemented(&mut self, ins: &Instruction) {
        self.report.unimplemented.push((self.eip, format!("{:?}", ins.mnemonic()).to_lowercase()));
        self.sync_out(ALL);
        let eip = self.k(I32, self.eip.into());
        self.call_helper(helpers::UNIMPLEMENTED, &[self.cpu, eip]);
        if cfg::ends_block(ins) {
            self.exit();
        } else {
            self.sync_in(ALL);
            self.last = None;
        }
    }

    fn operands_supported(&self, ins: &Instruction) -> bool {
        // xlatb's operand is [ebx + al], which `emit` addresses itself.
        if ins.mnemonic() == Mnemonic::Xlatb {
            return ins.memory_base() == Register::EBX;
        }
        for n in 0..ins.op_count() {
            let ok = match ins.op_kind(n) {
                OpKind::Register => {
                    let r = ins.op_register(n);
                    r.is_gpr32() || r.is_gpr16() || r.is_gpr8() || r.is_st() || r.is_mm() || r.is_xmm()
                }
                OpKind::Memory => {
                    let base = ins.memory_base();
                    let index = ins.memory_index();
                    (base == Register::None || base.is_gpr32())
                        && (index == Register::None || index.is_gpr32())
                        && ins.memory_segment() != Register::GS
                }
                OpKind::Immediate8
                | OpKind::Immediate8_2nd
                | OpKind::Immediate16
                | OpKind::Immediate32
                | OpKind::Immediate8to16
                | OpKind::Immediate8to32
                | OpKind::NearBranch32
                | OpKind::MemorySegESI
                | OpKind::MemoryESEDI => true,
                _ => false,
            };
            if !ok {
                return false;
            }
        }
        true
    }

    // ---- constants, memory and registers ----

    pub fn k(&mut self, ty: Type, v: u64) -> Value {
        let bits = ty.bits();
        let v = if bits >= 64 { v } else { v & ((1u64 << bits) - 1) };
        self.b.ins().iconst(ty, v as i64)
    }

    pub fn cpu_load(&mut self, ty: Type, offset: i32) -> Value {
        self.b.ins().load(ty, cpu_flags(), self.cpu, offset)
    }

    pub fn cpu_store(&mut self, v: Value, offset: i32) {
        self.b.ins().store(cpu_flags(), v, self.cpu, offset);
    }

    /// Host address of a guest address.
    pub fn host(&mut self, ea: Value) -> Value {
        let wide = self.b.ins().uextend(I64, ea);
        self.b.ins().iadd(self.mem, wide)
    }

    pub fn gload(&mut self, ty: Type, ea: Value) -> Value {
        let p = self.host(ea);
        self.b.ins().load(ty, guest_flags(), p, 0)
    }

    pub fn gstore(&mut self, v: Value, ea: Value) {
        let p = self.host(ea);
        self.b.ins().store(guest_flags(), v, p, 0);
    }

    pub fn reg32(&mut self, i: usize) -> Value {
        self.b.use_var(self.regs[i])
    }

    pub fn set_reg32(&mut self, i: usize, v: Value) {
        self.b.def_var(self.regs[i], v);
    }

    pub fn get_reg(&mut self, reg: Register) -> Value {
        let (i, part) = gpr(reg);
        let full = self.reg32(i);
        match part {
            Part::D => full,
            Part::W => self.b.ins().ireduce(I16, full),
            Part::L => self.b.ins().ireduce(I8, full),
            Part::H => {
                let s = self.b.ins().ushr_imm_s(full, 8);
                self.b.ins().ireduce(I8, s)
            }
        }
    }

    pub fn set_reg(&mut self, reg: Register, v: Value) {
        let (i, part) = gpr(reg);
        let new = match part {
            Part::D => v,
            Part::W | Part::L | Part::H => {
                let old = self.reg32(i);
                let (mask, shift) = match part {
                    Part::W => (0xffff_0000u32, 0),
                    Part::L => (0xffff_ff00, 0),
                    _ => (0xffff_00ff, 8),
                };
                let kept = self.b.ins().band_imm_s(old, i64::from(mask));
                let mut ins = self.b.ins().uextend(I32, v);
                if shift != 0 {
                    ins = self.b.ins().ishl_imm_s(ins, shift);
                }
                self.b.ins().bor(kept, ins)
            }
        };
        self.set_reg32(i, new);
    }

    /// Effective address of the memory operand, including an `fs:` base.
    pub fn ea(&mut self, ins: &Instruction) -> Value {
        let a = self.ea_noseg(ins);
        if ins.memory_segment() == Register::FS {
            let base = self.cpu_load(I32, OFF_FS_BASE);
            self.b.ins().iadd(a, base)
        } else {
            a
        }
    }

    fn ea_noseg(&mut self, ins: &Instruction) -> Value {
        let disp = ins.memory_displacement32();
        let mut acc: Option<Value> = None;
        if ins.memory_base() != Register::None {
            acc = Some(self.get_reg(ins.memory_base()));
        }
        if ins.memory_index() != Register::None {
            let mut idx = self.get_reg(ins.memory_index());
            let scale = ins.memory_index_scale();
            if scale > 1 {
                idx = self.b.ins().ishl_imm_s(idx, i64::from(scale.trailing_zeros()));
            }
            acc = Some(match acc {
                Some(a) => self.b.ins().iadd(a, idx),
                None => idx,
            });
        }
        match acc {
            Some(a) if disp == 0 => a,
            Some(a) => self.b.ins().iadd_imm_s(a, i64::from(disp as i32)),
            None => self.k(I32, disp.into()),
        }
    }

    pub fn op_ty(&self, ins: &Instruction, n: u32) -> Type {
        match ins.op_kind(n) {
            OpKind::Register => int_ty(ins.op_register(n).size()),
            _ => int_ty(ins.memory_size().size()),
        }
    }

    pub fn loc(&mut self, ins: &Instruction, n: u32) -> Loc {
        match ins.op_kind(n) {
            OpKind::Register => Loc::Reg(ins.op_register(n)),
            OpKind::Memory => Loc::Mem(self.ea(ins)),
            _ => Loc::Imm(ins.immediate(n)),
        }
    }

    pub fn get(&mut self, loc: Loc, ty: Type) -> Value {
        match loc {
            Loc::Reg(r) => self.get_reg(r),
            Loc::Mem(a) => self.gload(ty, a),
            Loc::Imm(v) => self.k(ty, v),
        }
    }

    pub fn put(&mut self, loc: Loc, v: Value) {
        match loc {
            Loc::Reg(r) => self.set_reg(r, v),
            Loc::Mem(a) => self.gstore(v, a),
            Loc::Imm(_) => unreachable!("store to an immediate"),
        }
    }

    pub fn push(&mut self, v: Value) {
        let size = self.b.func.dfg.value_type(v).bytes();
        let sp = self.reg32(ESP);
        let sp = self.b.ins().iadd_imm_s(sp, -i64::from(size));
        self.set_reg32(ESP, sp);
        self.gstore(v, sp);
    }

    pub fn pop(&mut self, ty: Type) -> Value {
        let sp = self.reg32(ESP);
        let v = self.gload(ty, sp);
        let sp = self.b.ins().iadd_imm_s(sp, i64::from(ty.bytes()));
        self.set_reg32(ESP, sp);
        v
    }

    // ---- state synchronisation ----

    fn load_regs(&mut self) {
        for i in 0..8 {
            let v = self.cpu_load(I32, OFF_REGS + 4 * i as i32);
            self.b.def_var(self.regs[i], v);
        }
    }

    fn store_regs(&mut self) {
        for i in 0..8 {
            let v = self.b.use_var(self.regs[i]);
            self.cpu_store(v, OFF_REGS + 4 * i as i32);
        }
    }

    /// Writes the flags in `mask` into `cpu.eflags`.
    pub fn store_flags(&mut self, mask: u8) {
        if mask == 0 {
            return;
        }
        let mut e = self.cpu_load(I32, OFF_EFLAGS);
        for (f, bit) in FLAG_BITS {
            if mask & f != 0 {
                let v = self.b.use_var(self.flags[flag_index(f)]);
                let v = self.b.ins().uextend(I32, v);
                let v = self.b.ins().ishl_imm_s(v, i64::from(bit));
                e = self.b.ins().band_imm_s(e, !(1i64 << bit) & 0xffff_ffff);
                e = self.b.ins().bor(e, v);
            }
        }
        self.cpu_store(e, OFF_EFLAGS);
    }

    /// Reads the flags in `mask` from `cpu.eflags`.
    fn load_flags(&mut self, mask: u8) {
        if mask == 0 {
            return;
        }
        let e = self.cpu_load(I32, OFF_EFLAGS);
        self.flags_from(e, mask);
    }

    /// Sets the flag variables in `mask` from an EFLAGS image.
    fn flags_from(&mut self, e: Value, mask: u8) {
        for (f, bit) in FLAG_BITS {
            if mask & f != 0 {
                let v = self.bit_of(e, bit);
                self.b.def_var(self.flags[flag_index(f)], v);
            }
        }
    }

    /// Writes registers, the given flags and the x87 state to the `Cpu`.
    pub fn sync_out(&mut self, flags: u8) {
        self.store_regs();
        self.store_flags(flags);
        self.fpu_store();
    }

    /// Reloads registers, the given flags and the x87 state from the `Cpu`.
    pub fn sync_in(&mut self, flags: u8) {
        self.load_regs();
        self.load_flags(flags);
        self.fpu_load();
    }

    // ---- calls ----

    pub fn call_helper(&mut self, h: Helper, args: &[Value]) -> Option<Value> {
        let f = match self.helper_refs.get(h.name) {
            Some(&f) => f,
            None => {
                let mut sig = self.module.make_signature();
                let ty = |t: helpers::Ty| match t {
                    helpers::Ty::Ptr => I64,
                    helpers::Ty::I32 => I32,
                    helpers::Ty::F64 => F64,
                };
                sig.params.extend(h.params.iter().map(|&t| AbiParam::new(ty(t))));
                sig.returns.extend(h.ret.map(|t| AbiParam::new(ty(t))));
                let id = self
                    .module
                    .declare_function(h.name, Linkage::Import, &sig)
                    .unwrap_or_else(|e| panic!("helper {} declared twice: {e}", h.name));
                let f = self.module.declare_func_in_func(id, self.b.func);
                self.helper_refs.insert(h.name, f);
                f
            }
        };
        let call = self.b.ins().call(f, args);
        self.b.inst_results(call).first().copied()
    }

    /// Calls the guest function behind `symbol`; falls back to dispatching
    /// to `target` if the symbol cannot be declared.
    fn call_symbol(&mut self, symbol: &str, target: Value) {
        let f = match self.symbol_refs.get(symbol) {
            Some(&f) => Some(f),
            None => {
                let sig = guest_signature(&*self.module);
                match self.module.declare_function(symbol, Linkage::Import, &sig) {
                    Ok(id) => {
                        let f = self.module.declare_func_in_func(id, self.b.func);
                        self.symbol_refs.insert(symbol.to_string(), f);
                        Some(f)
                    }
                    Err(e) => {
                        self.error.get_or_insert(anyhow!("declaring {symbol}: {e}"));
                        None
                    }
                }
            }
        };
        match f {
            Some(f) => {
                self.b.ins().call(f, &[self.cpu]);
            }
            None => {
                self.call_helper(helpers::DISPATCH, &[self.cpu, target]);
            }
        }
    }

    /// Runs the guest code at a static address as a call.
    fn call_static(&mut self, target: u32) {
        let t = self.k(I32, target.into());
        match self.resolver.function_symbol(target) {
            Some(sym) => self.call_symbol(&sym, t),
            None => {
                self.call_helper(helpers::DISPATCH, &[self.cpu, t]);
            }
        }
    }

    /// Leaves the function: the guest state is synced and the host returns.
    pub fn exit(&mut self) {
        self.b.ins().return_(&[]);
        self.done = true;
    }

    /// Continues at a static address: a block of this function or a tail
    /// call to another one.
    fn goto(&mut self, target: u32) {
        self.fpu_normalize();
        match self.cfg.block_at.get(&target) {
            Some(&bi) => {
                let blk = self.blocks[bi];
                self.b.ins().jump(blk, &[]);
                self.done = true;
            }
            None => self.tail_static(target),
        }
    }

    /// Jumps to code outside the function, which may read the flags.
    fn tail_static(&mut self, target: u32) {
        self.sync_out(ALL);
        self.call_static(target);
        self.exit();
    }

    /// Indirect jump out of the function: a tail call, a return through a
    /// jump or a non-local transfer, as the `xiii_jump` helper decides.
    fn tail_dynamic(&mut self, target: Value) {
        self.sync_out(ALL);
        let entry_esp = self.entry_esp;
        let dispatch = self.call_helper(helpers::JUMP, &[self.cpu, target, entry_esp]).unwrap();
        let call = self.b.create_block();
        let done = self.b.create_block();
        self.b.ins().brif(dispatch, call, &[], done, &[]);
        self.b.switch_to_block(call);
        self.call_helper(helpers::DISPATCH, &[self.cpu, target]);
        self.b.ins().jump(done, &[]);
        self.b.switch_to_block(done);
        self.exit();
    }

    /// An indirect jump the analysis could not resolve (hand-written code
    /// indexing a table from a negative key, for example) often lands on a
    /// block of the same function: those continue in this host frame, as
    /// long as the stack is still this function's. Anything else leaves
    /// through [`Self::tail_dynamic`].
    fn unresolved_jump(&mut self, target: Value) {
        let esp = self.reg32(ESP);
        let own_stack = self.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, esp, self.entry_esp);
        let local = self.b.create_block();
        let leave = self.b.create_block();
        self.b.set_cold_block(leave);
        self.b.ins().brif(own_stack, local, &[], leave, &[]);
        self.b.switch_to_block(local);
        let mut switch = Switch::new();
        for (i, block) in self.cfg.blocks.iter().enumerate() {
            switch.set_entry(u128::from(block.start), self.blocks[i]);
        }
        switch.emit(&mut self.b, target, leave);
        self.b.switch_to_block(leave);
        self.tail_dynamic(target);
    }

    /// After a guest call returned to the host: checks that the callee
    /// returned to this call site (return address `ret` pushed at `slot`)
    /// and otherwise lets the runtime decide whether to continue, return
    /// at once or resume a block of this function.
    fn check_return(&mut self, ret: u32, slot: Value) {
        let returned = self.cpu_load(I32, OFF_RET_ADDR);
        let expected = self.k(I32, ret.into());
        let normal = self.b.ins().icmp(IntCC::Equal, returned, expected);
        let cont = self.b.create_block();
        let slow = self.b.create_block();
        self.b.set_cold_block(slow);
        self.b.ins().brif(normal, cont, &[], slow, &[]);

        self.b.switch_to_block(slow);
        let entry_esp = self.entry_esp;
        let function = self.k(I32, self.function_entry.into());
        let action = self
            .call_helper(helpers::RETURNED, &[self.cpu, expected, slot, entry_esp, function])
            .unwrap();
        let leave = self.b.create_block();
        self.b.set_cold_block(leave);
        let not_continue = self.b.ins().icmp_imm_s(IntCC::NotEqual, action, helpers::ACTION_CONTINUE);
        let other = self.b.create_block();
        self.b.set_cold_block(other);
        self.b.ins().brif(not_continue, other, &[], cont, &[]);
        self.b.switch_to_block(other);
        match self.resume_target() {
            Some(resume) => {
                let is_resume = self.b.ins().icmp_imm_s(IntCC::Equal, action, helpers::ACTION_RESUME);
                self.b.ins().brif(is_resume, resume, &[], leave, &[]);
            }
            None => {
                self.b.ins().jump(leave, &[]);
            }
        }
        self.b.switch_to_block(leave);
        self.b.ins().return_(&[]);
        self.b.switch_to_block(cont);
    }

    /// The block that resumes at `cpu.resume_eip`, if the function has
    /// resume points. Its body is emitted by [`Self::emit_resume_block`].
    fn resume_target(&mut self) -> Option<Block> {
        if self.resume_points.is_empty() {
            return None;
        }
        if self.resume_block.is_none() {
            let block = self.b.create_block();
            self.b.set_cold_block(block);
            self.resume_block = Some(block);
        }
        self.resume_block
    }

    /// Fills the resume block: reload every piece of guest state, then
    /// switch on `cpu.resume_eip` to the block it names.
    fn emit_resume_block(&mut self) {
        let Some(block) = self.resume_block else { return };
        self.b.switch_to_block(block);
        self.done = false;
        if let Some(fpu) = &mut self.fpu {
            fpu.delta = 0;
        }
        self.sync_in(ALL);
        let eip = self.cpu_load(I32, OFF_RESUME_EIP);
        let unknown = self.b.create_block();
        self.b.set_cold_block(unknown);
        let mut switch = Switch::new();
        for point in self.resume_points.clone() {
            let target = self.blocks[self.cfg.block_at[&point]];
            switch.set_entry(u128::from(point), target);
        }
        switch.emit(&mut self.b, eip, unknown);
        self.b.switch_to_block(unknown);
        self.sync_out(ALL);
        self.call_helper(helpers::UNIMPLEMENTED, &[self.cpu, eip]);
        self.b.ins().return_(&[]);
    }

    /// Host block for a branch to `target`; targets outside the function
    /// get a block that tail-calls them.
    fn branch_block(&mut self, target: u32, exits: &mut Vec<(Block, u32)>) -> Block {
        match self.cfg.block_at.get(&target) {
            Some(&bi) => self.blocks[bi],
            None => {
                let blk = self.b.create_block();
                exits.push((blk, target));
                blk
            }
        }
    }

    fn emit_exits(&mut self, exits: Vec<(Block, u32)>) {
        for (blk, target) in exits {
            self.b.switch_to_block(blk);
            self.done = false;
            self.tail_static(target);
        }
        self.done = true;
    }

    fn branch(&mut self, cond: Value, taken: u32, fall: u32) {
        self.fpu_normalize();
        let mut exits = Vec::new();
        let t = self.branch_block(taken, &mut exits);
        let f = self.branch_block(fall, &mut exits);
        self.b.ins().brif(cond, t, &[], f, &[]);
        self.done = true;
        self.emit_exits(exits);
    }

    // ---- flags ----

    pub fn flag(&mut self, f: u8) -> Value {
        self.b.use_var(self.flags[flag_index(f)])
    }

    pub fn set_flag(&mut self, f: u8, v: Value) {
        self.set_flag_if(f, v, None);
    }

    /// Sets a flag the instruction must produce; with `nz`, only when `nz`
    /// is non-zero (count-dependent writes).
    fn set_flag_if(&mut self, f: u8, v: Value, nz: Option<Value>) {
        if self.need & f == 0 {
            return;
        }
        let v = match nz {
            Some(c) => {
                let old = self.flag(f);
                self.b.ins().select(c, v, old)
            }
            None => v,
        };
        self.b.def_var(self.flags[flag_index(f)], v);
    }

    /// Bit `bit` of `v` as an `i8` 0/1.
    pub fn bit_of(&mut self, v: Value, bit: u32) -> Value {
        let ty = self.b.func.dfg.value_type(v);
        let s = if bit == 0 { v } else { self.b.ins().ushr_imm_s(v, i64::from(bit)) };
        let s = if ty == I8 { s } else { self.b.ins().ireduce(I8, s) };
        self.b.ins().band_imm_s(s, 1)
    }

    fn msb(&mut self, v: Value) -> Value {
        let bits = self.b.func.dfg.value_type(v).bits();
        self.bit_of(v, bits - 1)
    }

    fn parity(&mut self, v: Value) -> Value {
        let ty = self.b.func.dfg.value_type(v);
        let lo = if ty == I8 { v } else { self.b.ins().ireduce(I8, v) };
        let n = self.b.ins().popcnt(lo);
        let odd = self.b.ins().band_imm_s(n, 1);
        self.b.ins().bxor_imm_s(odd, 1)
    }

    fn szp(&mut self, res: Value, nz: Option<Value>) {
        if self.need & ZF != 0 {
            let z = self.b.ins().icmp_imm_s(IntCC::Equal, res, 0);
            self.set_flag_if(ZF, z, nz);
        }
        if self.need & SF != 0 {
            let s = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, res, 0);
            self.set_flag_if(SF, s, nz);
        }
        if self.need & PF != 0 {
            let p = self.parity(res);
            self.set_flag_if(PF, p, nz);
        }
    }

    fn af(&mut self, a: Value, b: Value, res: Value) {
        if self.need & AF != 0 {
            let x = self.b.ins().bxor(a, b);
            let x = self.b.ins().bxor(x, res);
            let v = self.bit_of(x, 4);
            self.set_flag(AF, v);
        }
    }

    fn wide(&mut self, v: Value) -> Value {
        if self.b.func.dfg.value_type(v) == I64 { v } else { self.b.ins().uextend(I64, v) }
    }

    /// Flags of `res = a + b (+ carry)`; `with_cf` false keeps CF (inc).
    fn flags_add(&mut self, a: Value, b: Value, res: Value, carry: Option<Value>, with_cf: bool) {
        if with_cf && self.need & CF != 0 {
            let c = match carry {
                None => self.b.ins().icmp(IntCC::UnsignedLessThan, res, a),
                Some(c) => {
                    let bits = self.b.func.dfg.value_type(a).bits();
                    let (wa, wb, wc) = (self.wide(a), self.wide(b), self.wide(c));
                    let s = self.b.ins().iadd(wa, wb);
                    let s = self.b.ins().iadd(s, wc);
                    self.bit_of(s, bits)
                }
            };
            self.set_flag(CF, c);
        }
        if self.need & OF != 0 {
            let x = self.b.ins().bxor(a, res);
            let y = self.b.ins().bxor(b, res);
            let z = self.b.ins().band(x, y);
            let o = self.msb(z);
            self.set_flag(OF, o);
        }
        self.af(a, b, res);
        self.szp(res, None);
        self.last = Some(FlagSrc::Res { res });
    }

    /// Flags of `res = a - b (- borrow)`; `with_cf` false keeps CF (dec).
    fn flags_sub(&mut self, a: Value, b: Value, res: Value, borrow: Option<Value>, with_cf: bool) {
        if with_cf && self.need & CF != 0 {
            let c = match borrow {
                None => self.b.ins().icmp(IntCC::UnsignedLessThan, a, b),
                Some(c) => {
                    let (wa, wb, wc) = (self.wide(a), self.wide(b), self.wide(c));
                    let s = self.b.ins().iadd(wb, wc);
                    self.b.ins().icmp(IntCC::UnsignedLessThan, wa, s)
                }
            };
            self.set_flag(CF, c);
        }
        if self.need & OF != 0 {
            let x = self.b.ins().bxor(a, b);
            let y = self.b.ins().bxor(a, res);
            let z = self.b.ins().band(x, y);
            let o = self.msb(z);
            self.set_flag(OF, o);
        }
        self.af(a, b, res);
        self.szp(res, None);
        self.last = if with_cf && borrow.is_none() {
            Some(FlagSrc::Sub { a, b, res })
        } else {
            Some(FlagSrc::Res { res })
        };
    }

    fn flags_logic(&mut self, res: Value) {
        let zero = self.b.ins().iconst(I8, 0);
        self.set_flag(CF, zero);
        self.set_flag(OF, zero);
        self.set_flag(AF, zero);
        self.szp(res, None);
        self.last = Some(FlagSrc::Logic { res });
    }

    /// Evaluates a condition code as an `i8` 0/1.
    pub fn cond(&mut self, cc: ConditionCode) -> Value {
        use ConditionCode as C;
        if let Some(v) = self.fused_cond(cc) {
            return v;
        }
        let v = match cc {
            C::o | C::no => self.flag(OF),
            C::b | C::ae => self.flag(CF),
            C::e | C::ne => self.flag(ZF),
            C::be | C::a => {
                let c = self.flag(CF);
                let z = self.flag(ZF);
                self.b.ins().bor(c, z)
            }
            C::s | C::ns => self.flag(SF),
            C::p | C::np => self.flag(PF),
            C::l | C::ge => {
                let s = self.flag(SF);
                let o = self.flag(OF);
                self.b.ins().bxor(s, o)
            }
            C::le | C::g => {
                let s = self.flag(SF);
                let o = self.flag(OF);
                let x = self.b.ins().bxor(s, o);
                let z = self.flag(ZF);
                self.b.ins().bor(x, z)
            }
            C::None => return self.b.ins().iconst(I8, 1),
        };
        if matches!(cc, C::no | C::ae | C::ne | C::a | C::ns | C::np | C::ge | C::g) {
            self.b.ins().bxor_imm_s(v, 1)
        } else {
            v
        }
    }

    fn fused_cond(&mut self, cc: ConditionCode) -> Option<Value> {
        use ConditionCode as C;
        let ins = |t: &mut Self, c: IntCC, x: Value, y: Value| Some(t.b.ins().icmp(c, x, y));
        let imm = |t: &mut Self, c: IntCC, x: Value| Some(t.b.ins().icmp_imm_s(c, x, 0));
        match self.last? {
            FlagSrc::Sub { a, b, res } => match cc {
                C::b => ins(self, IntCC::UnsignedLessThan, a, b),
                C::ae => ins(self, IntCC::UnsignedGreaterThanOrEqual, a, b),
                C::e => ins(self, IntCC::Equal, a, b),
                C::ne => ins(self, IntCC::NotEqual, a, b),
                C::be => ins(self, IntCC::UnsignedLessThanOrEqual, a, b),
                C::a => ins(self, IntCC::UnsignedGreaterThan, a, b),
                C::l => ins(self, IntCC::SignedLessThan, a, b),
                C::ge => ins(self, IntCC::SignedGreaterThanOrEqual, a, b),
                C::le => ins(self, IntCC::SignedLessThanOrEqual, a, b),
                C::g => ins(self, IntCC::SignedGreaterThan, a, b),
                C::s => imm(self, IntCC::SignedLessThan, res),
                C::ns => imm(self, IntCC::SignedGreaterThanOrEqual, res),
                _ => None,
            },
            FlagSrc::Logic { res } => match cc {
                C::e | C::be => imm(self, IntCC::Equal, res),
                C::ne | C::a => imm(self, IntCC::NotEqual, res),
                C::s | C::l => imm(self, IntCC::SignedLessThan, res),
                C::ns | C::ge => imm(self, IntCC::SignedGreaterThanOrEqual, res),
                C::le => imm(self, IntCC::SignedLessThanOrEqual, res),
                C::g => imm(self, IntCC::SignedGreaterThan, res),
                C::b | C::o => Some(self.b.ins().iconst(I8, 0)),
                C::ae | C::no => Some(self.b.ins().iconst(I8, 1)),
                _ => None,
            },
            FlagSrc::Res { res } => match cc {
                C::e => imm(self, IntCC::Equal, res),
                C::ne => imm(self, IntCC::NotEqual, res),
                C::s => imm(self, IntCC::SignedLessThan, res),
                C::ns => imm(self, IntCC::SignedGreaterThanOrEqual, res),
                _ => None,
            },
        }
    }

    /// Builds an EFLAGS image from `cpu.eflags` and the flag variables.
    fn eflags_image(&mut self) -> Value {
        let e = self.cpu_load(I32, OFF_EFLAGS);
        let mut e = self.b.ins().band_imm_s(e, i64::from(!EFLAGS_ARITH));
        for (f, bit) in FLAG_BITS {
            let v = self.flag(f);
            let v = self.b.ins().uextend(I32, v);
            let v = self.b.ins().ishl_imm_s(v, i64::from(bit));
            e = self.b.ins().bor(e, v);
        }
        self.b.ins().bor_imm_s(e, 0x202)
    }

    // ---- instructions ----

    /// Translates one instruction; false when it is not supported (before
    /// any IR is emitted for it).
    fn emit(&mut self, ins: &Instruction) -> bool {
        use Mnemonic as X;
        if cfg::is_x87(ins) {
            return self.x87(ins);
        }
        match ins.mnemonic() {
            X::Nop | X::Wait | X::Pause | X::Prefetchnta | X::Prefetcht0 | X::Prefetcht1 | X::Prefetcht2 | X::Prefetchw
            | X::Prefetch | X::Lfence | X::Sfence => {}
            X::Mfence => {
                self.b.ins().fence();
            }
            X::Mov if ins.op_kind(0) == OpKind::Register && !ins.op_register(0).is_gpr() => return self.simd(ins),
            X::Mov if ins.op_kind(1) == OpKind::Register && !ins.op_register(1).is_gpr() => return self.simd(ins),
            X::Mov => {
                let ty = self.op_ty(ins, 0);
                let src = self.loc(ins, 1);
                let v = self.get(src, ty);
                let dst = self.loc(ins, 0);
                self.put(dst, v);
            }
            X::Movzx | X::Movsx => {
                let dty = self.op_ty(ins, 0);
                let sty = self.op_ty(ins, 1);
                let src = self.loc(ins, 1);
                let v = self.get(src, sty);
                let v = if ins.mnemonic() == X::Movzx {
                    self.b.ins().uextend(dty, v)
                } else {
                    self.b.ins().sextend(dty, v)
                };
                self.put(Loc::Reg(ins.op_register(0)), v);
            }
            X::Lea => {
                let a = self.ea_noseg(ins);
                let ty = self.op_ty(ins, 0);
                let a = if ty == I32 { a } else { self.b.ins().ireduce(ty, a) };
                self.put(Loc::Reg(ins.op_register(0)), a);
            }
            X::Add | X::Or | X::Adc | X::Sbb | X::And | X::Sub | X::Xor | X::Cmp | X::Test => self.alu(ins),
            X::Inc | X::Dec => self.inc_dec(ins),
            X::Neg => {
                let ty = self.op_ty(ins, 0);
                let dst = self.loc(ins, 0);
                let a = self.get(dst, ty);
                let res = self.b.ins().ineg(a);
                if self.need & CF != 0 {
                    let c = self.b.ins().icmp_imm_s(IntCC::NotEqual, a, 0);
                    self.set_flag(CF, c);
                }
                let zero = self.k(ty, 0);
                self.flags_sub(zero, a, res, None, false);
                self.put(dst, res);
            }
            X::Not => {
                let ty = self.op_ty(ins, 0);
                let dst = self.loc(ins, 0);
                let a = self.get(dst, ty);
                let res = self.b.ins().bnot(a);
                self.put(dst, res);
            }
            X::Mul | X::Imul if ins.op_count() == 1 => self.mul_wide(ins),
            X::Imul => {
                let ty = self.op_ty(ins, 0);
                let (x, y) = if ins.op_count() == 2 { (0, 1) } else { (1, 2) };
                let lx = self.loc(ins, x);
                let a = self.get(lx, ty);
                let ly = self.loc(ins, y);
                let c = self.get(ly, ty);
                let res = self.b.ins().imul(a, c);
                if self.need & (CF | OF) != 0 {
                    let wa = self.b.ins().sextend(I64, a);
                    let wc = self.b.ins().sextend(I64, c);
                    let full = self.b.ins().imul(wa, wc);
                    let back = self.b.ins().sextend(I64, res);
                    let ov = self.b.ins().icmp(IntCC::NotEqual, full, back);
                    self.set_flag(CF, ov);
                    self.set_flag(OF, ov);
                }
                self.mul_misc_flags(res);
                self.put(Loc::Reg(ins.op_register(0)), res);
            }
            X::Div | X::Idiv => self.div(ins),
            X::Shl | X::Sal | X::Shr | X::Sar | X::Rol | X::Ror | X::Rcl | X::Rcr => self.shift(ins),
            X::Shld | X::Shrd => self.shift_double(ins),
            X::Bt | X::Bts | X::Btr | X::Btc => self.bit_test(ins),
            X::Bsf | X::Bsr => {
                let ty = self.op_ty(ins, 0);
                let ls = self.loc(ins, 1);
                let src = self.get(ls, ty);
                let dst = Loc::Reg(ins.op_register(0));
                let old = self.get(dst, ty);
                let zero = self.b.ins().icmp_imm_s(IntCC::Equal, src, 0);
                let idx = if ins.mnemonic() == X::Bsf {
                    self.b.ins().ctz(src)
                } else {
                    let lz = self.b.ins().clz(src);
                    let top = self.k(ty, u64::from(ty.bits() - 1));
                    self.b.ins().isub(top, lz)
                };
                let v = self.b.ins().select(zero, old, idx);
                self.put(dst, v);
                self.set_flag(ZF, zero);
            }
            X::Bswap => {
                let r = ins.op_register(0);
                if r.size() != 4 {
                    return false;
                }
                let v = self.get_reg(r);
                let v = self.b.ins().bswap(v);
                self.set_reg(r, v);
            }
            X::Xchg => self.xchg(ins),
            X::Cmpxchg => self.cmpxchg(ins),
            X::Cmpxchg8b => self.cmpxchg8b(ins),
            X::Xadd => self.xadd(ins),
            X::Cbw => {
                let v = self.get_reg(Register::AL);
                let v = self.b.ins().sextend(I16, v);
                self.set_reg(Register::AX, v);
            }
            X::Cwde => {
                let v = self.get_reg(Register::AX);
                let v = self.b.ins().sextend(I32, v);
                self.set_reg32(EAX, v);
            }
            X::Cwd => {
                let v = self.get_reg(Register::AX);
                let v = self.b.ins().sshr_imm_s(v, 15);
                self.set_reg(Register::DX, v);
            }
            X::Cdq => {
                let v = self.reg32(EAX);
                let v = self.b.ins().sshr_imm_s(v, 31);
                self.set_reg32(EDX, v);
            }
            X::Seto | X::Setno | X::Setb | X::Setae | X::Sete | X::Setne | X::Setbe | X::Seta | X::Sets
            | X::Setns | X::Setp | X::Setnp | X::Setl | X::Setge | X::Setle | X::Setg => {
                let c = self.cond(ins.condition_code());
                let dst = self.loc(ins, 0);
                self.put(dst, c);
            }
            X::Cmovo | X::Cmovno | X::Cmovb | X::Cmovae | X::Cmove | X::Cmovne | X::Cmovbe | X::Cmova
            | X::Cmovs | X::Cmovns | X::Cmovp | X::Cmovnp | X::Cmovl | X::Cmovge | X::Cmovle | X::Cmovg => {
                let ty = self.op_ty(ins, 0);
                let c = self.cond(ins.condition_code());
                let ls = self.loc(ins, 1);
                let v = self.get(ls, ty);
                let dst = Loc::Reg(ins.op_register(0));
                let old = self.get(dst, ty);
                let v = self.b.ins().select(c, v, old);
                self.put(dst, v);
            }
            X::Push => {
                let ty = if ins.stack_pointer_increment() == -2 { I16 } else { I32 };
                let src = self.loc(ins, 0);
                let v = match src {
                    Loc::Imm(v) => self.k(ty, v),
                    _ => self.get(src, ty),
                };
                self.push(v);
            }
            X::Pop => {
                let ty = if ins.stack_pointer_increment() == 2 { I16 } else { I32 };
                let v = self.pop(ty);
                let dst = self.loc(ins, 0);
                self.put(dst, v);
            }
            X::Pushad => {
                let sp = self.reg32(ESP);
                for r in [EAX, ECX, EDX, EBX, ESP, EBP, ESI, EDI] {
                    let v = if r == ESP { sp } else { self.reg32(r) };
                    self.push(v);
                }
            }
            X::Popad => {
                for r in [EDI, ESI, EBP, ESP, EBX, EDX, ECX, EAX] {
                    let v = self.pop(I32);
                    if r != ESP {
                        self.set_reg32(r, v);
                    }
                }
            }
            X::Pushfd => {
                let e = self.eflags_image();
                self.push(e);
            }
            X::Popfd => {
                let v = self.pop(I32);
                let v = self.b.ins().bor_imm_s(v, 2);
                self.cpu_store(v, OFF_EFLAGS);
                let need = self.need;
                self.flags_from(v, need);
            }
            X::Lahf => {
                let e = self.eflags_image();
                let v = self.b.ins().band_imm_s(e, 0xd5);
                let v = self.b.ins().bor_imm_s(v, 2);
                let v = self.b.ins().ireduce(I8, v);
                self.set_reg(Register::AH, v);
            }
            X::Sahf => {
                let ah = self.get_reg(Register::AH);
                let ah = self.b.ins().uextend(I32, ah);
                let need = self.need & (SF | ZF | AF | PF | CF);
                self.flags_from(ah, need);
            }
            X::Clc | X::Stc => {
                let v = self.b.ins().iconst(I8, i64::from(ins.mnemonic() == X::Stc));
                self.set_flag(CF, v);
            }
            X::Cmc => {
                let c = self.flag(CF);
                let c = self.b.ins().bxor_imm_s(c, 1);
                self.set_flag(CF, c);
            }
            X::Cld | X::Std => {
                let e = self.cpu_load(I32, OFF_EFLAGS);
                let e = if ins.mnemonic() == X::Std {
                    self.b.ins().bor_imm_s(e, i64::from(EFLAGS_DF))
                } else {
                    self.b.ins().band_imm_s(e, i64::from(!EFLAGS_DF))
                };
                self.cpu_store(e, OFF_EFLAGS);
            }
            X::Enter => {
                let size = ins.immediate(0) as u16;
                let level = (ins.immediate(1) & 31) as u32;
                let bp = self.reg32(EBP);
                self.push(bp);
                let frame = self.reg32(ESP);
                let mut bp = bp;
                for _ in 1..level {
                    bp = self.b.ins().iadd_imm_s(bp, -4);
                    let v = self.gload(I32, bp);
                    self.push(v);
                }
                if level > 0 {
                    self.push(frame);
                }
                self.set_reg32(EBP, frame);
                let sp = self.reg32(ESP);
                let sp = self.b.ins().iadd_imm_s(sp, -i64::from(size));
                self.set_reg32(ESP, sp);
            }
            X::Leave => {
                let bp = self.reg32(EBP);
                self.set_reg32(ESP, bp);
                let v = self.pop(I32);
                self.set_reg32(EBP, v);
            }
            X::Xlatb => {
                let al = self.get_reg(Register::AL);
                let al = self.b.ins().uextend(I32, al);
                let bx = self.reg32(EBX);
                let mut a = self.b.ins().iadd(bx, al);
                if ins.segment_prefix() == Register::FS {
                    let base = self.cpu_load(I32, OFF_FS_BASE);
                    a = self.b.ins().iadd(a, base);
                }
                let v = self.gload(I8, a);
                self.set_reg(Register::AL, v);
            }
            X::Movsb | X::Movsw | X::Movsd | X::Stosb | X::Stosw | X::Stosd | X::Lodsb | X::Lodsw | X::Lodsd
            | X::Cmpsb | X::Cmpsw | X::Cmpsd | X::Scasb | X::Scasw | X::Scasd
                if ins.op_kind(0) == OpKind::MemorySegESI
                    || ins.op_kind(0) == OpKind::MemoryESEDI
                    || (ins.op_count() > 1 && ins.op_kind(1) == OpKind::MemorySegESI)
                    || (ins.op_count() > 1 && ins.op_kind(1) == OpKind::MemoryESEDI) =>
            {
                self.string_op(ins)
            }
            X::Cpuid => {
                self.store_regs();
                self.call_helper(helpers::CPUID, &[self.cpu]);
                self.load_regs();
            }
            X::Rdtsc => {
                self.store_regs();
                self.call_helper(helpers::RDTSC, &[self.cpu]);
                self.load_regs();
            }
            X::Int3 | X::Int | X::Int1 | X::Ud0 | X::Ud1 | X::Ud2 | X::Hlt => {
                let vector = match ins.mnemonic() {
                    X::Int3 => 3,
                    X::Int1 => 1,
                    X::Int => ins.immediate(0) as u32,
                    X::Hlt => 13,
                    _ => 6,
                };
                self.sync_out(ALL);
                let eip = self.k(I32, self.eip.into());
                let v = self.k(I32, vector.into());
                self.call_helper(helpers::INTERRUPT, &[self.cpu, eip, v]);
                self.exit();
            }
            X::Jmp => self.jmp(ins),
            X::Jo | X::Jno | X::Jb | X::Jae | X::Je | X::Jne | X::Jbe | X::Ja | X::Js | X::Jns | X::Jp | X::Jnp
            | X::Jl | X::Jge | X::Jle | X::Jg => {
                let c = self.cond(ins.condition_code());
                self.branch(c, ins.near_branch32(), ins.next_ip32());
            }
            X::Jecxz | X::Loop | X::Loope | X::Loopne => {
                let cx = self.reg32(ECX);
                let c = if ins.mnemonic() == X::Jecxz {
                    self.b.ins().icmp_imm_s(IntCC::Equal, cx, 0)
                } else {
                    let cx = self.b.ins().iadd_imm_s(cx, -1);
                    self.set_reg32(ECX, cx);
                    let nz = self.b.ins().icmp_imm_s(IntCC::NotEqual, cx, 0);
                    match ins.mnemonic() {
                        X::Loope => {
                            let z = self.flag(ZF);
                            self.b.ins().band(nz, z)
                        }
                        X::Loopne => {
                            let z = self.flag(ZF);
                            let nz2 = self.b.ins().bxor_imm_s(z, 1);
                            self.b.ins().band(nz, nz2)
                        }
                        _ => nz,
                    }
                };
                self.branch(c, ins.near_branch32(), ins.next_ip32());
            }
            X::Call => self.call(ins),
            X::Ret => {
                let extra = if ins.op_count() == 1 { ins.immediate(0) as i64 } else { 0 };
                let slot = self.reg32(ESP);
                let ret = self.gload(I32, slot);
                self.cpu_store(ret, OFF_RET_ADDR);
                self.cpu_store(slot, OFF_RET_SLOT);
                let sp = self.b.ins().iadd_imm_s(slot, 4 + extra);
                self.set_reg32(ESP, sp);
                self.sync_out(if self.cfg.returns_flags { ALL } else { 0 });
                self.exit();
            }
            _ => return self.simd(ins),
        }
        true
    }

    fn alu(&mut self, ins: &Instruction) {
        use Mnemonic as X;
        let ty = self.op_ty(ins, 0);
        let m = ins.mnemonic();
        let ls = self.loc(ins, 1);
        let b = self.get(ls, ty);
        let dst = self.loc(ins, 0);
        let same_reg = ins.op_kind(0) == OpKind::Register
            && ins.op_kind(1) == OpKind::Register
            && ins.op_register(0) == ins.op_register(1);
        let atomic = ins.has_lock_prefix() && matches!(dst, Loc::Mem(_));
        let a = if atomic && matches!(m, X::Add | X::Sub | X::And | X::Or | X::Xor) {
            let Loc::Mem(ea) = dst else { unreachable!() };
            let p = self.host(ea);
            let (op, v) = match m {
                X::Add => (AtomicRmwOp::Add, b),
                X::Sub => (AtomicRmwOp::Sub, b),
                X::And => (AtomicRmwOp::And, b),
                X::Or => (AtomicRmwOp::Or, b),
                _ => (AtomicRmwOp::Xor, b),
            };
            let old = self.b.ins().atomic_rmw(ty, guest_flags(), op, p, v);
            let res = self.alu_result(m, old, b, None);
            self.alu_flags(m, old, b, res, None);
            return;
        } else {
            self.get(dst, ty)
        };
        let carry = if matches!(m, X::Adc | X::Sbb) {
            let c = self.flag(CF);
            Some(if ty == I8 { c } else { self.b.ins().uextend(ty, c) })
        } else {
            None
        };
        let res = if same_reg && matches!(m, X::Xor | X::Sub) {
            self.k(ty, 0)
        } else {
            self.alu_result(m, a, b, carry)
        };
        self.alu_flags(m, a, b, res, carry);
        if !matches!(m, X::Cmp | X::Test) {
            self.put(dst, res);
        }
    }

    fn alu_result(&mut self, m: Mnemonic, a: Value, b: Value, carry: Option<Value>) -> Value {
        use Mnemonic as X;
        match m {
            X::Add => self.b.ins().iadd(a, b),
            X::Adc => {
                let s = self.b.ins().iadd(a, b);
                self.b.ins().iadd(s, carry.unwrap())
            }
            X::Sub | X::Cmp => self.b.ins().isub(a, b),
            X::Sbb => {
                let s = self.b.ins().isub(a, b);
                self.b.ins().isub(s, carry.unwrap())
            }
            X::And | X::Test => self.b.ins().band(a, b),
            X::Or => self.b.ins().bor(a, b),
            _ => self.b.ins().bxor(a, b),
        }
    }

    fn alu_flags(&mut self, m: Mnemonic, a: Value, b: Value, res: Value, carry: Option<Value>) {
        use Mnemonic as X;
        match m {
            X::Add | X::Adc => self.flags_add(a, b, res, carry, true),
            X::Sub | X::Cmp | X::Sbb => self.flags_sub(a, b, res, carry, true),
            _ => self.flags_logic(res),
        }
    }

    fn inc_dec(&mut self, ins: &Instruction) {
        let ty = self.op_ty(ins, 0);
        let dst = self.loc(ins, 0);
        let one = self.k(ty, 1);
        let inc = ins.mnemonic() == Mnemonic::Inc;
        let (a, res) = match dst {
            Loc::Mem(ea) if ins.has_lock_prefix() => {
                let p = self.host(ea);
                let op = if inc { AtomicRmwOp::Add } else { AtomicRmwOp::Sub };
                let old = self.b.ins().atomic_rmw(ty, guest_flags(), op, p, one);
                let res = if inc { self.b.ins().iadd(old, one) } else { self.b.ins().isub(old, one) };
                (old, res)
            }
            _ => {
                let a = self.get(dst, ty);
                let res = if inc { self.b.ins().iadd(a, one) } else { self.b.ins().isub(a, one) };
                self.put(dst, res);
                (a, res)
            }
        };
        if inc {
            self.flags_add(a, one, res, None, false);
        } else {
            self.flags_sub(a, one, res, None, false);
        }
    }

    /// SF, ZF, PF and AF after a multiplication (architecturally undefined).
    fn mul_misc_flags(&mut self, low: Value) {
        let zero = self.b.ins().iconst(I8, 0);
        self.set_flag(AF, zero);
        self.szp(low, None);
    }

    /// One-operand `mul`/`imul`: the accumulator times the operand into the
    /// double-width accumulator pair.
    fn mul_wide(&mut self, ins: &Instruction) {
        let ty = self.op_ty(ins, 0);
        let bits = ty.bits();
        let signed = ins.mnemonic() == Mnemonic::Imul;
        let ls = self.loc(ins, 0);
        let src = self.get(ls, ty);
        let acc_reg = match bits {
            8 => Register::AL,
            16 => Register::AX,
            _ => Register::EAX,
        };
        let acc = self.get_reg(acc_reg);
        let ext = |t: &mut Self, v: Value| {
            if signed { t.b.ins().sextend(I64, v) } else { t.b.ins().uextend(I64, v) }
        };
        let wa = ext(self, acc);
        let ws = ext(self, src);
        let p = self.b.ins().imul(wa, ws);
        let low = self.b.ins().ireduce(ty, p);
        let hi = self.b.ins().ushr_imm_s(p, i64::from(bits));
        let high = self.b.ins().ireduce(ty, hi);
        match bits {
            8 => {
                let ax = self.b.ins().ireduce(I16, p);
                self.set_reg(Register::AX, ax);
            }
            16 => {
                self.set_reg(Register::AX, low);
                self.set_reg(Register::DX, high);
            }
            _ => {
                self.set_reg32(EAX, low);
                self.set_reg32(EDX, high);
            }
        }
        if self.need & (CF | OF) != 0 {
            let ov = if signed {
                let back = self.b.ins().sextend(I64, low);
                self.b.ins().icmp(IntCC::NotEqual, p, back)
            } else {
                self.b.ins().icmp_imm_s(IntCC::NotEqual, high, 0)
            };
            self.set_flag(CF, ov);
            self.set_flag(OF, ov);
        }
        self.mul_misc_flags(low);
    }

    fn div(&mut self, ins: &Instruction) {
        let ty = self.op_ty(ins, 0);
        let bits = ty.bits();
        let signed = ins.mnemonic() == Mnemonic::Idiv;
        let ls = self.loc(ins, 0);
        let src = self.get(ls, ty);
        // Dividend: AX, DX:AX or EDX:EAX as a 64-bit value.
        let dividend = match bits {
            8 => {
                let ax = self.get_reg(Register::AX);
                if signed { self.b.ins().sextend(I64, ax) } else { self.b.ins().uextend(I64, ax) }
            }
            16 => {
                let ax = self.get_reg(Register::AX);
                let dx = self.get_reg(Register::DX);
                let ax = self.b.ins().uextend(I32, ax);
                let dx = self.b.ins().uextend(I32, dx);
                let dx = self.b.ins().ishl_imm_s(dx, 16);
                let v = self.b.ins().bor(dx, ax);
                if signed { self.b.ins().sextend(I64, v) } else { self.b.ins().uextend(I64, v) }
            }
            _ => {
                let eax = self.reg32(EAX);
                let edx = self.reg32(EDX);
                let lo = self.b.ins().uextend(I64, eax);
                let hi = self.b.ins().uextend(I64, edx);
                let hi = self.b.ins().ishl_imm_s(hi, 32);
                self.b.ins().bor(hi, lo)
            }
        };
        let divisor = if signed { self.b.ins().sextend(I64, src) } else { self.b.ins().uextend(I64, src) };

        let trap = self.b.create_block();
        let ok = self.b.create_block();
        let cont = self.b.create_block();
        self.b.set_cold_block(trap);
        let zero = self.b.ins().icmp_imm_s(IntCC::Equal, divisor, 0);
        self.b.ins().brif(zero, trap, &[], ok, &[]);

        self.b.switch_to_block(trap);
        self.sync_out(0);
        let eip = self.k(I32, self.eip.into());
        self.call_helper(helpers::DIVIDE_ERROR, &[self.cpu, eip]);
        self.b.ins().return_(&[]);

        self.b.switch_to_block(ok);
        let (q, r, overflow) = if signed {
            // Avoid the host trap on MIN / -1: divide by 1 and negate.
            let minus1 = self.b.ins().icmp_imm_s(IntCC::Equal, divisor, -1);
            let one = self.b.ins().iconst(I64, 1);
            let d = self.b.ins().select(minus1, one, divisor);
            let q = self.b.ins().sdiv(dividend, d);
            let r = self.b.ins().srem(dividend, d);
            let neg = self.b.ins().ineg(dividend);
            let q = self.b.ins().select(minus1, neg, q);
            let low = self.b.ins().ireduce(ty, q);
            let back = self.b.ins().sextend(I64, low);
            let mut overflow = self.b.ins().icmp(IntCC::NotEqual, back, q);
            let is_min = self.b.ins().icmp_imm_s(IntCC::Equal, dividend, i64::MIN);
            let min_ov = self.b.ins().band(is_min, minus1);
            overflow = self.b.ins().bor(overflow, min_ov);
            (q, r, overflow)
        } else {
            let q = self.b.ins().udiv(dividend, divisor);
            let r = self.b.ins().urem(dividend, divisor);
            let hi = self.b.ins().ushr_imm_s(q, i64::from(bits));
            let overflow = self.b.ins().icmp_imm_s(IntCC::NotEqual, hi, 0);
            (q, r, overflow)
        };
        self.b.ins().brif(overflow, trap, &[], cont, &[]);

        self.b.switch_to_block(cont);
        let q = self.b.ins().ireduce(ty, q);
        let r = self.b.ins().ireduce(ty, r);
        match bits {
            8 => {
                self.set_reg(Register::AL, q);
                self.set_reg(Register::AH, r);
            }
            16 => {
                self.set_reg(Register::AX, q);
                self.set_reg(Register::DX, r);
            }
            _ => {
                self.set_reg32(EAX, q);
                self.set_reg32(EDX, r);
            }
        }
    }

    /// Count operand of a shift, masked to 5 bits, as an `i64`, and whether
    /// it is a run-time value.
    fn shift_count(&mut self, ins: &Instruction, n: u32) -> (Value, bool) {
        match ins.op_kind(n) {
            OpKind::Register => {
                let cl = self.get_reg(ins.op_register(n));
                let c = self.b.ins().uextend(I64, cl);
                (self.b.ins().band_imm_s(c, 0x1f), true)
            }
            _ => (self.k(I64, ins.immediate(n) & 0x1f), false),
        }
    }

    fn shift(&mut self, ins: &Instruction) {
        use Mnemonic as X;
        if ins.op_kind(1) != OpKind::Register && ins.immediate(1) & 0x1f == 0 {
            return;
        }
        let ty = self.op_ty(ins, 0);
        let bits = ty.bits();
        let dst = self.loc(ins, 0);
        let a = self.get(dst, ty);
        let (cnt, dynamic) = self.shift_count(ins, 1);
        let nz = if dynamic { Some(self.b.ins().icmp_imm_s(IntCC::NotEqual, cnt, 0)) } else { None };
        let m = ins.mnemonic();
        let zero8 = self.b.ins().iconst(I8, 0);
        let (res, cf, of) = match m {
            X::Shl | X::Sal | X::Shr | X::Sar => {
                let w = if m == X::Sar { self.b.ins().sextend(I64, a) } else { self.b.ins().uextend(I64, a) };
                let (r, cf) = if matches!(m, X::Shl | X::Sal) {
                    let r = self.b.ins().ishl(w, cnt);
                    let cf = self.bit_of(r, bits);
                    (r, cf)
                } else {
                    let c1 = self.b.ins().iadd_imm_s(cnt, -1);
                    let s = if m == X::Sar { self.b.ins().sshr(w, c1) } else { self.b.ins().ushr(w, c1) };
                    let cf = self.bit_of(s, 0);
                    let r = if m == X::Sar { self.b.ins().sshr(w, cnt) } else { self.b.ins().ushr(w, cnt) };
                    (r, cf)
                };
                let res = self.b.ins().ireduce(ty, r);
                let of = match m {
                    X::Shl | X::Sal => {
                        let s = self.msb(res);
                        self.b.ins().bxor(s, cf)
                    }
                    X::Shr => self.msb(a),
                    _ => zero8,
                };
                (res, cf, of)
            }
            X::Rol | X::Ror => {
                let res = if m == X::Rol { self.b.ins().rotl(a, cnt) } else { self.b.ins().rotr(a, cnt) };
                let top = self.msb(res);
                if m == X::Rol {
                    let cf = self.bit_of(res, 0);
                    let of = self.b.ins().bxor(top, cf);
                    (res, cf, of)
                } else {
                    let next = self.bit_of(res, bits - 2);
                    let of = self.b.ins().bxor(top, next);
                    (res, top, of)
                }
            }
            _ => {
                // Rotate through carry: rotate the (bits + 1)-bit value CF:a.
                let n = self.b.ins().urem_imm_s(cnt, i64::from(bits + 1));
                let c = self.flag(CF);
                let c = self.b.ins().uextend(I64, c);
                let c = self.b.ins().ishl_imm_s(c, i64::from(bits));
                let wa = self.b.ins().uextend(I64, a);
                let v = self.b.ins().bor(c, wa);
                let width = self.k(I64, u64::from(bits + 1));
                let back = self.b.ins().isub(width, n);
                let (x, y) = if m == X::Rcl {
                    (self.b.ins().ishl(v, n), self.b.ins().ushr(v, back))
                } else {
                    (self.b.ins().ushr(v, n), self.b.ins().ishl(v, back))
                };
                let r = self.b.ins().bor(x, y);
                let res = self.b.ins().ireduce(ty, r);
                let cf = self.bit_of(r, bits);
                let top = self.msb(res);
                let of = if m == X::Rcl {
                    self.b.ins().bxor(top, cf)
                } else {
                    let next = self.bit_of(res, bits - 2);
                    self.b.ins().bxor(top, next)
                };
                (res, cf, of)
            }
        };
        let res = match nz {
            Some(c) if matches!(m, X::Rcl | X::Rcr | X::Rol | X::Ror) => {
                // A zero count leaves the operand unchanged (already true of
                // the computation, but the select keeps it obviously so).
                self.b.ins().select(c, res, a)
            }
            _ => res,
        };
        self.put(dst, res);
        self.set_flag_if(CF, cf, nz);
        self.set_flag_if(OF, of, nz);
        if matches!(m, X::Shl | X::Sal | X::Shr | X::Sar) {
            self.set_flag_if(AF, zero8, nz);
            self.szp(res, nz);
            if nz.is_none() {
                self.last = Some(FlagSrc::Res { res });
            }
        }
    }

    fn shift_double(&mut self, ins: &Instruction) {
        if ins.op_kind(2) != OpKind::Register && ins.immediate(2) & 0x1f == 0 {
            return;
        }
        let ty = self.op_ty(ins, 0);
        let bits = ty.bits();
        let dst = self.loc(ins, 0);
        let a = self.get(dst, ty);
        let src = self.get_reg(ins.op_register(1));
        let (cnt, dynamic) = self.shift_count(ins, 2);
        let nz = if dynamic { Some(self.b.ins().icmp_imm_s(IntCC::NotEqual, cnt, 0)) } else { None };
        let wa = self.b.ins().uextend(I64, a);
        let ws = self.b.ins().uextend(I64, src);
        let (res, cf) = if ins.mnemonic() == Mnemonic::Shld {
            let hi = self.b.ins().ishl_imm_s(wa, i64::from(bits));
            let cat = self.b.ins().bor(hi, ws);
            let r = self.b.ins().ishl(cat, cnt);
            let r = self.b.ins().ushr_imm_s(r, i64::from(bits));
            let back = self.k(I64, u64::from(2 * bits));
            let back = self.b.ins().isub(back, cnt);
            let c = self.b.ins().ushr(cat, back);
            (self.b.ins().ireduce(ty, r), self.bit_of(c, 0))
        } else {
            let hi = self.b.ins().ishl_imm_s(ws, i64::from(bits));
            let cat = self.b.ins().bor(hi, wa);
            let r = self.b.ins().ushr(cat, cnt);
            let c1 = self.b.ins().iadd_imm_s(cnt, -1);
            let c = self.b.ins().ushr(cat, c1);
            (self.b.ins().ireduce(ty, r), self.bit_of(c, 0))
        };
        let res = match nz {
            Some(c) => self.b.ins().select(c, res, a),
            None => res,
        };
        self.put(dst, res);
        let top = self.msb(res);
        let old_top = self.msb(a);
        let of = self.b.ins().bxor(top, old_top);
        let zero8 = self.b.ins().iconst(I8, 0);
        self.set_flag_if(CF, cf, nz);
        self.set_flag_if(OF, of, nz);
        self.set_flag_if(AF, zero8, nz);
        self.szp(res, nz);
    }

    fn bit_test(&mut self, ins: &Instruction) {
        use Mnemonic as X;
        let ty = self.op_ty(ins, 0);
        let bits = ty.bits();
        let m = ins.mnemonic();
        let (dst, bit) = match (ins.op_kind(0), ins.op_kind(1)) {
            (OpKind::Memory, OpKind::Register) => {
                // The bit offset is signed and may address beyond the operand.
                let ea = self.ea(ins);
                let off = self.get_reg(ins.op_register(1));
                let off = if ty == I32 { off } else { self.b.ins().sextend(I32, off) };
                let words = self.b.ins().sshr_imm_s(off, i64::from(bits.trailing_zeros()));
                let bytes = self.b.ins().imul_imm_s(words, i64::from(bits / 8));
                let a = self.b.ins().iadd(ea, bytes);
                let bit = self.b.ins().band_imm_s(off, i64::from(bits - 1));
                (Loc::Mem(a), bit)
            }
            (_, OpKind::Register) => {
                let off = self.get_reg(ins.op_register(1));
                let off = if ty == I32 { off } else { self.b.ins().uextend(I32, off) };
                let bit = self.b.ins().band_imm_s(off, i64::from(bits - 1));
                (self.loc(ins, 0), bit)
            }
            _ => {
                let bit = self.k(I32, ins.immediate(1) & u64::from(bits - 1));
                (self.loc(ins, 0), bit)
            }
        };
        let bit_t = if ty == I32 { bit } else { self.b.ins().ireduce(ty, bit) };
        let one = self.k(ty, 1);
        let mask = self.b.ins().ishl(one, bit_t);
        let old = match (dst, m) {
            (Loc::Mem(ea), X::Bts | X::Btr | X::Btc) if ins.has_lock_prefix() => {
                let p = self.host(ea);
                let (op, v) = match m {
                    X::Bts => (AtomicRmwOp::Or, mask),
                    X::Btr => (AtomicRmwOp::And, self.b.ins().bnot(mask)),
                    _ => (AtomicRmwOp::Xor, mask),
                };
                self.b.ins().atomic_rmw(ty, guest_flags(), op, p, v)
            }
            _ => {
                let old = self.get(dst, ty);
                let new = match m {
                    X::Bts => Some(self.b.ins().bor(old, mask)),
                    X::Btr => {
                        let inv = self.b.ins().bnot(mask);
                        Some(self.b.ins().band(old, inv))
                    }
                    X::Btc => Some(self.b.ins().bxor(old, mask)),
                    _ => None,
                };
                if let Some(new) = new {
                    self.put(dst, new);
                }
                old
            }
        };
        let s = self.b.ins().ushr(old, bit_t);
        let cf = self.bit_of(s, 0);
        self.set_flag(CF, cf);
    }

    fn xchg(&mut self, ins: &Instruction) {
        let ty = self.op_ty(ins, 0);
        match (ins.op_kind(0), ins.op_kind(1)) {
            (OpKind::Register, OpKind::Register) => {
                let (r0, r1) = (ins.op_register(0), ins.op_register(1));
                let a = self.get_reg(r0);
                let c = self.get_reg(r1);
                self.set_reg(r0, c);
                self.set_reg(r1, a);
            }
            (k0, _) => {
                // xchg with memory is always atomic.
                let reg = if k0 == OpKind::Memory { ins.op_register(1) } else { ins.op_register(0) };
                let ea = self.ea(ins);
                let p = self.host(ea);
                let v = self.get_reg(reg);
                let old = self.b.ins().atomic_rmw(ty, guest_flags(), AtomicRmwOp::Xchg, p, v);
                self.set_reg(reg, old);
            }
        }
    }

    fn cmpxchg(&mut self, ins: &Instruction) {
        let ty = self.op_ty(ins, 0);
        let acc_reg = match ty.bits() {
            8 => Register::AL,
            16 => Register::AX,
            _ => Register::EAX,
        };
        let acc = self.get_reg(acc_reg);
        let src = self.get_reg(ins.op_register(1));
        let dst = self.loc(ins, 0);
        let old = match dst {
            Loc::Mem(ea) if ins.has_lock_prefix() => {
                let p = self.host(ea);
                self.b.ins().atomic_cas(guest_flags(), p, acc, src)
            }
            _ => {
                let old = self.get(dst, ty);
                let eq = self.b.ins().icmp(IntCC::Equal, old, acc);
                let new = self.b.ins().select(eq, src, old);
                self.set_reg(acc_reg, old);
                self.put(dst, new);
                let res = self.b.ins().isub(acc, old);
                self.flags_sub(acc, old, res, None, true);
                return;
            }
        };
        self.set_reg(acc_reg, old);
        let res = self.b.ins().isub(acc, old);
        self.flags_sub(acc, old, res, None, true);
    }

    fn cmpxchg8b(&mut self, ins: &Instruction) {
        let ea = self.ea(ins);
        let pair = |t: &mut Self, hi: usize, lo: usize| {
            let h = t.reg32(hi);
            let l = t.reg32(lo);
            let h = t.b.ins().uextend(I64, h);
            let l = t.b.ins().uextend(I64, l);
            let h = t.b.ins().ishl_imm_s(h, 32);
            t.b.ins().bor(h, l)
        };
        let expected = pair(self, EDX, EAX);
        let new = pair(self, ECX, EBX);
        let old = if ins.has_lock_prefix() {
            let p = self.host(ea);
            self.b.ins().atomic_cas(guest_flags(), p, expected, new)
        } else {
            let old = self.gload(I64, ea);
            let eq = self.b.ins().icmp(IntCC::Equal, old, expected);
            let v = self.b.ins().select(eq, new, old);
            self.gstore(v, ea);
            old
        };
        let eq = self.b.ins().icmp(IntCC::Equal, old, expected);
        let lo = self.b.ins().ireduce(I32, old);
        let hi = self.b.ins().ushr_imm_s(old, 32);
        let hi = self.b.ins().ireduce(I32, hi);
        self.set_reg32(EAX, lo);
        self.set_reg32(EDX, hi);
        self.set_flag(ZF, eq);
    }

    fn xadd(&mut self, ins: &Instruction) {
        let ty = self.op_ty(ins, 0);
        let src_reg = ins.op_register(1);
        let src = self.get_reg(src_reg);
        let dst = self.loc(ins, 0);
        let old = match dst {
            Loc::Mem(ea) if ins.has_lock_prefix() => {
                let p = self.host(ea);
                self.b.ins().atomic_rmw(ty, guest_flags(), AtomicRmwOp::Add, p, src)
            }
            _ => self.get(dst, ty),
        };
        let sum = self.b.ins().iadd(old, src);
        self.set_reg(src_reg, old);
        if !(ins.has_lock_prefix() && matches!(dst, Loc::Mem(_))) {
            self.put(dst, sum);
        }
        self.flags_add(old, src, sum, None, true);
    }

    fn string_op(&mut self, ins: &Instruction) {
        use Mnemonic as X;
        let m = ins.mnemonic();
        let (ty, kind) = match m {
            X::Movsb => (I8, 0),
            X::Movsw => (I16, 0),
            X::Movsd => (I32, 0),
            X::Stosb => (I8, 1),
            X::Stosw => (I16, 1),
            X::Stosd => (I32, 1),
            X::Lodsb => (I8, 2),
            X::Lodsw => (I16, 2),
            X::Lodsd => (I32, 2),
            X::Cmpsb => (I8, 3),
            X::Cmpsw => (I16, 3),
            X::Cmpsd => (I32, 3),
            X::Scasb => (I8, 4),
            X::Scasw => (I16, 4),
            _ => (I32, 4),
        };
        let size = i64::from(ty.bytes());
        let acc = match ty.bits() {
            8 => Register::AL,
            16 => Register::AX,
            _ => Register::EAX,
        };
        let e = self.cpu_load(I32, OFF_EFLAGS);
        let df = self.b.ins().band_imm_s(e, i64::from(EFLAGS_DF));
        let fwd = self.k(I32, size as u64);
        let back = self.k(I32, (-size) as u64);
        let step = self.b.ins().select(df, back, fwd);
        let seg = if ins.segment_prefix() == Register::FS { Some(self.cpu_load(I32, OFF_FS_BASE)) } else { None };
        let repeat = ins.has_rep_prefix() || ins.has_repne_prefix();

        let (head, body, exit) = if repeat {
            let head = self.b.create_block();
            let body = self.b.create_block();
            let exit = self.b.create_block();
            self.b.ins().jump(head, &[]);
            self.b.switch_to_block(head);
            let cx = self.reg32(ECX);
            self.b.ins().brif(cx, body, &[], exit, &[]);
            self.b.switch_to_block(body);
            (Some(head), Some(body), Some(exit))
        } else {
            (None, None, None)
        };
        let _ = body;

        let si = self.reg32(ESI);
        let di = self.reg32(EDI);
        let src_addr = match seg {
            Some(base) => self.b.ins().iadd(si, base),
            None => si,
        };
        let mut equal = None;
        match kind {
            0 => {
                let v = self.gload(ty, src_addr);
                self.gstore(v, di);
            }
            1 => {
                let v = self.get_reg(acc);
                self.gstore(v, di);
            }
            2 => {
                let v = self.gload(ty, src_addr);
                self.set_reg(acc, v);
            }
            _ => {
                let (a, b) = if kind == 3 {
                    (self.gload(ty, src_addr), self.gload(ty, di))
                } else {
                    (self.get_reg(acc), self.gload(ty, di))
                };
                let res = self.b.ins().isub(a, b);
                self.flags_sub(a, b, res, None, true);
                equal = Some(self.b.ins().icmp(IntCC::Equal, a, b));
            }
        }
        if matches!(kind, 0 | 2 | 3) {
            let si = self.b.ins().iadd(si, step);
            self.set_reg32(ESI, si);
        }
        if kind != 2 {
            let di = self.b.ins().iadd(di, step);
            self.set_reg32(EDI, di);
        }
        if let (Some(head), Some(exit)) = (head, exit) {
            let cx = self.reg32(ECX);
            let cx = self.b.ins().iadd_imm_s(cx, -1);
            self.set_reg32(ECX, cx);
            match equal {
                Some(eq) => {
                    // repe continues while equal, repne while different.
                    let cont = if ins.has_repne_prefix() { self.b.ins().bxor_imm_s(eq, 1) } else { eq };
                    self.b.ins().brif(cont, head, &[], exit, &[]);
                }
                None => {
                    self.b.ins().jump(head, &[]);
                }
            }
            self.b.switch_to_block(exit);
            self.last = None;
        }
    }

    fn call(&mut self, ins: &Instruction) {
        let ret = ins.next_ip32();
        match ins.op_kind(0) {
            OpKind::NearBranch32 => {
                let target = ins.near_branch32();
                let r = self.k(I32, ret.into());
                self.push(r);
                if target == ret {
                    // `call $+5; pop reg` reads EIP; nothing is called.
                    return;
                }
                let slot = self.reg32(ESP);
                self.sync_out(0);
                self.call_static(target);
                self.check_return(ret, slot);
            }
            _ => {
                let slot = self.import_slot(ins);
                let lt = self.loc(ins, 0);
                let target = self.get(lt, I32);
                let r = self.k(I32, ret.into());
                self.push(r);
                let stack_slot = self.reg32(ESP);
                self.sync_out(0);
                match slot.and_then(|s| self.resolver.import_symbol(s)) {
                    Some(sym) => self.call_symbol(&sym, target),
                    None => {
                        self.call_helper(helpers::DISPATCH, &[self.cpu, target]);
                    }
                }
                self.check_return(ret, stack_slot);
            }
        }
        let live = self.live_after;
        self.sync_in(live);
        self.last = None;
    }

    /// Absolute address of a `[disp32]` memory operand without registers.
    fn import_slot(&self, ins: &Instruction) -> Option<u32> {
        (ins.op_kind(0) == OpKind::Memory
            && ins.memory_base() == Register::None
            && ins.memory_index() == Register::None
            && ins.memory_segment() != Register::FS)
            .then(|| ins.memory_displacement32())
    }

    fn jmp(&mut self, ins: &Instruction) {
        if ins.op_kind(0) == OpKind::NearBranch32 {
            self.goto(ins.near_branch32());
            return;
        }
        if let Some(sym) = self.import_slot(ins).and_then(|s| self.resolver.import_symbol(s)) {
            let lt = self.loc(ins, 0);
            let target = self.get(lt, I32);
            self.sync_out(0);
            self.call_symbol(&sym, target);
            self.exit();
            return;
        }
        let table = self.switch_tables.get(&ins.ip32()).cloned();
        let lt = self.loc(ins, 0);
        let target = self.get(lt, I32);
        self.fpu_normalize();
        let Some(table) = table else {
            self.unresolved_jump(target);
            return;
        };
        let fallback = self.b.create_block();
        self.b.set_cold_block(fallback);
        // Targets outside the function are tail calls, like other exits.
        let mut exits = Vec::new();
        let mut unique: HashMap<u32, Block> = HashMap::new();
        let blocks: Vec<Block> = table
            .iter()
            .map(|&t| match unique.get(&t) {
                Some(&blk) => blk,
                None => {
                    let blk = self.branch_block(t, &mut exits);
                    unique.insert(t, blk);
                    blk
                }
            })
            .collect();
        let indexed = ins.op_kind(0) == OpKind::Memory
            && ins.memory_base() == Register::None
            && ins.memory_index() != Register::None
            && ins.memory_index_scale() == 4
            && ins.memory_segment() != Register::FS;
        if indexed {
            let idx = self.get_reg(ins.memory_index());
            let default = self.b.func.dfg.block_call(fallback, &[]);
            let calls: Vec<_> = blocks.iter().map(|&blk| self.b.func.dfg.block_call(blk, &[])).collect();
            let jt = self.b.create_jump_table(JumpTableData::new(default, &calls));
            self.b.ins().br_table(idx, jt);
        } else {
            let mut switch = Switch::new();
            for (&t, &blk) in &unique {
                switch.set_entry(u128::from(t), blk);
            }
            switch.emit(&mut self.b, target, fallback);
        }
        self.b.switch_to_block(fallback);
        self.tail_dynamic(target);
        self.emit_exits(exits);
    }
}

#[derive(Clone, Copy)]
enum Part {
    D,
    W,
    L,
    H,
}

fn gpr(reg: Register) -> (usize, Part) {
    let r = reg as u32;
    let rel = |base: Register| r.wrapping_sub(base as u32) as usize;
    if rel(Register::EAX) < 8 {
        (rel(Register::EAX), Part::D)
    } else if rel(Register::AX) < 8 {
        (rel(Register::AX), Part::W)
    } else if rel(Register::AL) < 4 {
        (rel(Register::AL), Part::L)
    } else if rel(Register::AH) < 4 {
        (rel(Register::AH), Part::H)
    } else {
        panic!("not a 32-bit-mode general register: {reg:?}")
    }
}

pub(super) fn int_ty(bytes: usize) -> Type {
    match bytes {
        1 => I8,
        2 => I16,
        4 => I32,
        8 => I64,
        _ => ir::types::I128,
    }
}
