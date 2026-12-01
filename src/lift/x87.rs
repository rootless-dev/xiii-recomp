//! x87 floating point.
//!
//! The eight registers are held in variables indexed relative to a run-time
//! `base` (the TOP field when the state was last loaded). Within a block the
//! number of pushes and pops is tracked statically in `delta`, so `ST(i)` is
//! a fixed variable and pushes and pops cost nothing; at block boundaries
//! the variables are renamed so that `delta` is zero again. Values are kept
//! with `f64` precision.

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::types::{F32, F64, I8, I16, I32, I64};
use cranelift_codegen::ir::{InstBuilder, Value};
use cranelift_frontend::Variable;
use cranelift_module::Module;
use iced_x86::{ConditionCode, Instruction, MemorySize, Mnemonic, OpKind, Register};

use super::cfg::{AF, CF, OF, PF, SF, ZF};
use super::helpers::{self, Helper};
use super::translate::{
    OFF_FPU, OFF_FPU_CONTROL, OFF_FPU_STATUS, OFF_FPU_TAGS, OFF_FPU_TOP, Tr, cpu_flags, guest_flags,
};

/// Status word bits C0, C1, C2 and C3.
const C0: u32 = 1 << 8;
const C1: u32 = 1 << 9;
const C2: u32 = 1 << 10;
const C3: u32 = 1 << 14;
const CC_MASK: u32 = C0 | C1 | C2 | C3;
const TOP_MASK: u32 = 0x3800;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Arith {
    Add,
    Sub,
    SubR,
    Mul,
    Div,
    DivR,
}

impl<'a, M: Module> Tr<'a, M> {
    fn fpu_vars(&self) -> ([Variable; 8], Variable, Variable, Variable, i32) {
        let f = self.fpu.as_ref().expect("function uses the FPU");
        (f.st, f.base, f.tags, f.sw, f.delta)
    }

    fn set_delta(&mut self, delta: i32) {
        self.fpu.as_mut().unwrap().delta = delta;
    }

    /// Host address of `cpu.fpu[(base + k) & 7]` minus `OFF_FPU`.
    fn st_slot(&mut self, base: Value, k: i32) -> Value {
        let i = self.b.ins().iadd_imm_s(base, i64::from(k));
        let i = self.b.ins().band_imm_s(i, 7);
        let off = self.b.ins().ishl_imm_s(i, 3);
        let off = self.b.ins().uextend(I64, off);
        self.b.ins().iadd(self.cpu, off)
    }

    /// Loads the x87 state from the `Cpu` into variables.
    pub(super) fn fpu_load(&mut self) {
        if self.fpu.is_none() {
            return;
        }
        let (st, base_v, tags_v, sw_v, _) = self.fpu_vars();
        let top = self.cpu_load(I32, OFF_FPU_TOP);
        let base = self.b.ins().band_imm_s(top, 7);
        self.b.def_var(base_v, base);
        for (k, var) in st.iter().enumerate() {
            let p = self.st_slot(base, k as i32);
            let v = self.b.ins().load(F64, cpu_flags(), p, OFF_FPU);
            self.b.def_var(*var, v);
        }
        let tags = self.cpu_load(I8, OFF_FPU_TAGS);
        let tags = self.b.ins().rotr(tags, base);
        self.b.def_var(tags_v, tags);
        let sw = self.b.ins().uload16(I32, cpu_flags(), self.cpu, OFF_FPU_STATUS);
        self.b.def_var(sw_v, sw);
        self.set_delta(0);
    }

    /// Writes the x87 state held in variables to the `Cpu`.
    pub(super) fn fpu_store(&mut self) {
        if self.fpu.is_none() {
            return;
        }
        let (st, base_v, tags_v, _, delta) = self.fpu_vars();
        let base = self.b.use_var(base_v);
        for (k, var) in st.iter().enumerate() {
            let v = self.b.use_var(*var);
            let p = self.st_slot(base, k as i32);
            self.b.ins().store(cpu_flags(), v, p, OFF_FPU);
        }
        let top = self.fpu_top(base, delta);
        self.cpu_store(top, OFF_FPU_TOP);
        let tags = self.b.use_var(tags_v);
        let tags = self.b.ins().rotl(tags, base);
        self.cpu_store(tags, OFF_FPU_TAGS);
        let sw = self.status_word();
        self.b.ins().istore16(cpu_flags(), sw, self.cpu, OFF_FPU_STATUS);
    }

    fn fpu_top(&mut self, base: Value, delta: i32) -> Value {
        let t = self.b.ins().iadd_imm_s(base, i64::from(delta));
        self.b.ins().band_imm_s(t, 7)
    }

    /// The status word with the current TOP, as an `i32`.
    fn status_word(&mut self) -> Value {
        let (_, base_v, _, sw_v, delta) = self.fpu_vars();
        let base = self.b.use_var(base_v);
        let top = self.fpu_top(base, delta);
        let top = self.b.ins().ishl_imm_s(top, 11);
        let sw = self.b.use_var(sw_v);
        let sw = self.b.ins().band_imm_s(sw, i64::from(!TOP_MASK & 0xffff));
        self.b.ins().bor(sw, top)
    }

    /// Renames the register variables so that `delta` becomes zero.
    pub(super) fn fpu_normalize(&mut self) {
        let Some(fpu) = &self.fpu else { return };
        if fpu.delta == 0 {
            return;
        }
        let (st, base_v, tags_v, _, delta) = self.fpu_vars();
        let base = self.b.use_var(base_v);
        let base = self.fpu_top(base, delta);
        self.b.def_var(base_v, base);
        let d = delta.rem_euclid(8) as usize;
        let vals: Vec<Value> = (0..8).map(|k| self.b.use_var(st[(k + d) & 7])).collect();
        for (k, v) in vals.into_iter().enumerate() {
            self.b.def_var(st[k], v);
        }
        let tags = self.b.use_var(tags_v);
        let tags = self.b.ins().rotr_imm_s(tags, d as i64);
        self.b.def_var(tags_v, tags);
        self.set_delta(0);
    }

    fn slot(&self, i: u32) -> usize {
        let delta = self.fpu.as_ref().unwrap().delta;
        (delta + i as i32).rem_euclid(8) as usize
    }

    fn st(&mut self, i: u32) -> Value {
        let var = self.fpu.as_ref().unwrap().st[self.slot(i)];
        self.b.use_var(var)
    }

    fn set_st(&mut self, i: u32, v: Value) {
        let var = self.fpu.as_ref().unwrap().st[self.slot(i)];
        self.b.def_var(var, v);
    }

    fn set_tag(&mut self, i: u32, valid: bool) {
        let bit = 1i64 << self.slot(i);
        let tags_v = self.fpu.as_ref().unwrap().tags;
        let tags = self.b.use_var(tags_v);
        let tags = if valid { self.b.ins().bor_imm_s(tags, bit) } else { self.b.ins().band_imm_s(tags, !bit & 0xff) };
        self.b.def_var(tags_v, tags);
    }

    fn fpush(&mut self, v: Value) {
        let delta = self.fpu.as_ref().unwrap().delta;
        self.set_delta(delta - 1);
        self.set_st(0, v);
        self.set_tag(0, true);
    }

    fn fpop(&mut self) {
        self.set_tag(0, false);
        let delta = self.fpu.as_ref().unwrap().delta;
        self.set_delta(delta + 1);
    }

    fn sti(ins: &Instruction, n: u32) -> u32 {
        ins.op_register(n) as u32 - Register::ST0 as u32
    }

    /// Replaces C0..C3 in the status word.
    fn set_cc(&mut self, bits: Value) {
        let sw_v = self.fpu.as_ref().unwrap().sw;
        let sw = self.b.use_var(sw_v);
        let sw = self.b.ins().band_imm_s(sw, i64::from(!CC_MASK & 0xffff));
        let sw = self.b.ins().bor(sw, bits);
        self.b.def_var(sw_v, sw);
    }

    /// `i8` 0/1 value shifted into an `i32` status bit.
    fn cc_bit(&mut self, v: Value, bit: u32) -> Value {
        let v = self.b.ins().uextend(I32, v);
        self.b.ins().ishl_imm_s(v, i64::from(bit.trailing_zeros()))
    }

    fn call_f64(&mut self, h: Helper, args: &[Value]) -> Value {
        self.call_helper(h, args).expect("helper returns a value")
    }

    /// Reads a memory operand as a float according to its size.
    fn fload_mem(&mut self, ins: &Instruction) -> Value {
        let ea = self.ea(ins);
        match ins.memory_size() {
            MemorySize::Float32 => {
                let v = self.gload(F32, ea);
                self.b.ins().fpromote(F64, v)
            }
            MemorySize::Float64 => self.gload(F64, ea),
            MemorySize::Float80 => {
                let p = self.host(ea);
                self.call_f64(helpers::F80_LOAD, &[p])
            }
            MemorySize::Int16 => {
                let p = self.host(ea);
                let v = self.b.ins().sload16(I32, guest_flags(), p, 0);
                self.b.ins().fcvt_from_sint(F64, v)
            }
            MemorySize::Int32 => {
                let v = self.gload(I32, ea);
                self.b.ins().fcvt_from_sint(F64, v)
            }
            _ => {
                let v = self.gload(I64, ea);
                self.b.ins().fcvt_from_sint(F64, v)
            }
        }
    }

    fn mem_size_ok(ins: &Instruction) -> bool {
        matches!(
            ins.memory_size(),
            MemorySize::Float32
                | MemorySize::Float64
                | MemorySize::Float80
                | MemorySize::Int16
                | MemorySize::Int32
                | MemorySize::Int64
        )
    }

    /// Source operand: memory, or the second register operand.
    fn fsrc(&mut self, ins: &Instruction) -> Value {
        if ins.op_kind(0) == OpKind::Memory {
            self.fload_mem(ins)
        } else {
            let n = if ins.op_count() == 2 { 1 } else { 0 };
            let i = Self::sti(ins, n);
            self.st(i)
        }
    }

    /// Rounds according to the rounding-control field of the control word.
    fn round_rc(&mut self, x: Value) -> Value {
        let cw = self.b.ins().uload16(I32, cpu_flags(), self.cpu, OFF_FPU_CONTROL);
        let rc = self.b.ins().ushr_imm_s(cw, 10);
        let rc = self.b.ins().band_imm_s(rc, 3);
        let near = self.b.ins().nearest(x);
        let down = self.b.ins().floor(x);
        let up = self.b.ins().ceil(x);
        let zero = self.b.ins().trunc(x);
        let is_up = self.b.ins().icmp_imm_s(IntCC::Equal, rc, 2);
        let r = self.b.ins().select(is_up, up, zero);
        let is_down = self.b.ins().icmp_imm_s(IntCC::Equal, rc, 1);
        let r = self.b.ins().select(is_down, down, r);
        let is_near = self.b.ins().icmp_imm_s(IntCC::Equal, rc, 0);
        self.b.ins().select(is_near, near, r)
    }

    /// Converts to a `bits`-wide integer as `fist` does: out of range and
    /// NaN give the integer indefinite value.
    fn to_int(&mut self, r: Value, bits: u32) -> Value {
        let limit = (1u64 << (bits - 1)) as f64;
        let lo = self.b.ins().f64const(-limit);
        let hi = self.b.ins().f64const(limit);
        let ge = self.b.ins().fcmp(FloatCC::GreaterThanOrEqual, r, lo);
        let lt = self.b.ins().fcmp(FloatCC::LessThan, r, hi);
        let ok = self.b.ins().band(ge, lt);
        let wide = if bits == 64 { I64 } else { I32 };
        let v = self.b.ins().fcvt_to_sint_sat(wide, r);
        let indefinite = self.k(wide, 1u64 << (bits - 1));
        let v = self.b.ins().select(ok, v, indefinite);
        if bits == 16 { self.b.ins().ireduce(I16, v) } else { v }
    }

    fn fstore_mem(&mut self, ins: &Instruction, v: Value, truncate: bool) {
        let ea = self.ea(ins);
        match ins.memory_size() {
            MemorySize::Float32 => {
                let f = self.b.ins().fdemote(F32, v);
                self.gstore(f, ea);
            }
            MemorySize::Float64 => self.gstore(v, ea),
            MemorySize::Float80 => {
                let p = self.host(ea);
                self.call_helper(helpers::F80_STORE, &[p, v]);
            }
            size => {
                let bits = match size {
                    MemorySize::Int16 => 16,
                    MemorySize::Int32 => 32,
                    _ => 64,
                };
                let r = if truncate { self.b.ins().trunc(v) } else { self.round_rc(v) };
                let i = self.to_int(r, bits);
                self.gstore(i, ea);
            }
        }
    }

    /// C0/C2/C3 of a comparison of `a` with `b`.
    fn fcom(&mut self, a: Value, b: Value) {
        let lt = self.b.ins().fcmp(FloatCC::UnorderedOrLessThan, a, b);
        let un = self.b.ins().fcmp(FloatCC::Unordered, a, b);
        let eq = self.b.ins().fcmp(FloatCC::UnorderedOrEqual, a, b);
        let c0 = self.cc_bit(lt, C0);
        let c2 = self.cc_bit(un, C2);
        let c3 = self.cc_bit(eq, C3);
        let v = self.b.ins().bor(c0, c2);
        let v = self.b.ins().bor(v, c3);
        self.set_cc(v);
    }

    /// ZF/PF/CF of `fcomi` and `fucomi`.
    fn fcomi(&mut self, a: Value, b: Value) {
        let lt = self.b.ins().fcmp(FloatCC::UnorderedOrLessThan, a, b);
        let un = self.b.ins().fcmp(FloatCC::Unordered, a, b);
        let eq = self.b.ins().fcmp(FloatCC::UnorderedOrEqual, a, b);
        let zero = self.b.ins().iconst(I8, 0);
        self.set_flag(ZF, eq);
        self.set_flag(PF, un);
        self.set_flag(CF, lt);
        self.set_flag(OF, zero);
        self.set_flag(SF, zero);
        self.set_flag(AF, zero);
    }

    fn fxam(&mut self) {
        let x = self.st(0);
        let tags_v = self.fpu.as_ref().unwrap().tags;
        let tags = self.b.use_var(tags_v);
        let slot = self.slot(0) as u32;
        let tag = self.bit_of(tags, slot);
        let empty = self.b.ins().bxor_imm_s(tag, 1);
        let bits = self.b.ins().bitcast(I64, cranelift_codegen::ir::MemFlagsData::new(), x);
        let sign = self.bit_of(bits, 63);
        let abs = self.b.ins().fabs(x);
        let nan = self.b.ins().fcmp(FloatCC::Unordered, x, x);
        let inf_c = self.b.ins().f64const(f64::INFINITY);
        let inf = self.b.ins().fcmp(FloatCC::Equal, abs, inf_c);
        let zero_c = self.b.ins().f64const(0.0);
        let zero = self.b.ins().fcmp(FloatCC::Equal, abs, zero_c);
        let min_c = self.b.ins().f64const(f64::MIN_POSITIVE);
        let small = self.b.ins().fcmp(FloatCC::LessThan, abs, min_c);
        let nz = self.b.ins().bxor_imm_s(zero, 1);
        let denormal = self.b.ins().band(small, nz);
        let special = self.b.ins().bor(nan, inf);
        let c0 = self.b.ins().bor(empty, special);
        let nan_or_zero = self.b.ins().bor(nan, zero);
        let not_nz = self.b.ins().bxor_imm_s(nan_or_zero, 1);
        let full = self.b.ins().bxor_imm_s(empty, 1);
        let c2 = self.b.ins().band(full, not_nz);
        let zd = self.b.ins().bor(zero, denormal);
        let c3 = self.b.ins().bor(empty, zd);
        let c0 = self.cc_bit(c0, C0);
        let c1 = self.cc_bit(sign, C1);
        let c2 = self.cc_bit(c2, C2);
        let c3 = self.cc_bit(c3, C3);
        let v = self.b.ins().bor(c0, c1);
        let v = self.b.ins().bor(v, c2);
        let v = self.b.ins().bor(v, c3);
        self.set_cc(v);
    }

    /// Translates an x87 instruction; false if unsupported (no IR emitted).
    pub(super) fn x87(&mut self, ins: &Instruction) -> bool {
        use Mnemonic as X;
        let m = ins.mnemonic();
        let has_mem = (0..ins.op_count()).any(|n| ins.op_kind(n) == OpKind::Memory);
        let mem_needs_size = !matches!(
            m,
            X::Fnstsw
                | X::Fstsw
                | X::Fnstcw
                | X::Fstcw
                | X::Fldcw
                | X::Fnstenv
                | X::Fstenv
                | X::Fldenv
                | X::Fnsave
                | X::Fsave
                | X::Frstor
        );
        if self.fpu.is_none() || (has_mem && mem_needs_size && !Self::mem_size_ok(ins)) {
            return false;
        }
        match m {
            X::Fnop | X::Wait => {}
            X::Fld => {
                let v = self.fsrc(ins);
                self.fpush(v);
            }
            X::Fild => {
                let v = self.fload_mem(ins);
                self.fpush(v);
            }
            X::Fst | X::Fstp => {
                let v = self.st(0);
                if ins.op_kind(0) == OpKind::Memory {
                    self.fstore_mem(ins, v, false);
                } else {
                    let i = Self::sti(ins, 0);
                    self.set_st(i, v);
                    if m == X::Fstp {
                        // fstp st(i) marks st(i) valid before the pop.
                        self.set_tag(i, true);
                    }
                }
                if m == X::Fstp {
                    self.fpop();
                }
            }
            X::Fist | X::Fistp | X::Fisttp => {
                let v = self.st(0);
                self.fstore_mem(ins, v, m == X::Fisttp);
                if m != X::Fist {
                    self.fpop();
                }
            }
            X::Fxch => {
                let i = if ins.op_count() == 2 { Self::sti(ins, 1) } else { 1 };
                let a = self.st(0);
                let b = self.st(i);
                self.set_st(0, b);
                self.set_st(i, a);
            }
            X::Fadd | X::Faddp | X::Fiadd => self.farith(ins, Arith::Add),
            X::Fsub | X::Fsubp | X::Fisub => self.farith(ins, Arith::Sub),
            X::Fsubr | X::Fsubrp | X::Fisubr => self.farith(ins, Arith::SubR),
            X::Fmul | X::Fmulp | X::Fimul => self.farith(ins, Arith::Mul),
            X::Fdiv | X::Fdivp | X::Fidiv => self.farith(ins, Arith::Div),
            X::Fdivr | X::Fdivrp | X::Fidivr => self.farith(ins, Arith::DivR),
            X::Fchs | X::Fabs | X::Fsqrt | X::Frndint => {
                let x = self.st(0);
                let v = match m {
                    X::Fchs => self.b.ins().fneg(x),
                    X::Fabs => self.b.ins().fabs(x),
                    X::Fsqrt => self.b.ins().sqrt(x),
                    _ => self.round_rc(x),
                };
                self.set_st(0, v);
            }
            X::Fld1 | X::Fldz | X::Fldpi | X::Fldl2e | X::Fldl2t | X::Fldlg2 | X::Fldln2 => {
                let c = match m {
                    X::Fld1 => 1.0,
                    X::Fldz => 0.0,
                    X::Fldpi => std::f64::consts::PI,
                    X::Fldl2e => std::f64::consts::LOG2_E,
                    X::Fldl2t => std::f64::consts::LOG2_10,
                    X::Fldlg2 => std::f64::consts::LOG10_2,
                    _ => std::f64::consts::LN_2,
                };
                let v = self.b.ins().f64const(c);
                self.fpush(v);
            }
            X::Fcom | X::Fcomp | X::Fucom | X::Fucomp | X::Ficom | X::Ficomp => {
                let a = self.st(0);
                let b = if ins.op_count() == 0 { self.st(1) } else { self.fsrc(ins) };
                self.fcom(a, b);
                if matches!(m, X::Fcomp | X::Fucomp | X::Ficomp) {
                    self.fpop();
                }
            }
            X::Fcompp | X::Fucompp => {
                let a = self.st(0);
                let b = self.st(1);
                self.fcom(a, b);
                self.fpop();
                self.fpop();
            }
            X::Fcomi | X::Fcomip | X::Fucomi | X::Fucomip => {
                let a = self.st(0);
                let b = self.fsrc(ins);
                self.fcomi(a, b);
                if matches!(m, X::Fcomip | X::Fucomip) {
                    self.fpop();
                }
            }
            X::Ftst => {
                let a = self.st(0);
                let z = self.b.ins().f64const(0.0);
                self.fcom(a, z);
            }
            X::Fxam => self.fxam(),
            X::Fnstsw | X::Fstsw => {
                let sw = self.status_word();
                let sw = self.b.ins().ireduce(I16, sw);
                if ins.op_kind(0) == OpKind::Register {
                    self.set_reg(Register::AX, sw);
                } else {
                    let ea = self.ea(ins);
                    self.gstore(sw, ea);
                }
            }
            X::Fnstcw | X::Fstcw => {
                let cw = self.cpu_load(I16, OFF_FPU_CONTROL);
                let ea = self.ea(ins);
                self.gstore(cw, ea);
            }
            X::Fldcw => {
                let ea = self.ea(ins);
                let cw = self.gload(I16, ea);
                self.cpu_store(cw, OFF_FPU_CONTROL);
            }
            X::Fninit | X::Finit => {
                let (_, base_v, tags_v, sw_v, _) = self.fpu_vars();
                let zero = self.b.ins().iconst(I32, 0);
                self.b.def_var(base_v, zero);
                self.b.def_var(sw_v, zero);
                let zero8 = self.b.ins().iconst(I8, 0);
                self.b.def_var(tags_v, zero8);
                self.set_delta(0);
                let cw = self.b.ins().iconst(I16, 0x37f);
                self.cpu_store(cw, OFF_FPU_CONTROL);
            }
            X::Fnstenv | X::Fstenv | X::Fldenv | X::Fnsave | X::Fsave | X::Frstor => {
                let h = match m {
                    X::Fnstenv | X::Fstenv => helpers::FNSTENV,
                    X::Fldenv => helpers::FLDENV,
                    X::Fnsave | X::Fsave => helpers::FNSAVE,
                    _ => helpers::FRSTOR,
                };
                let ea = self.ea(ins);
                let p = self.host(ea);
                self.fpu_store();
                self.call_helper(h, &[self.cpu, p]);
                self.fpu_load();
            }
            X::Fnclex | X::Fclex => {
                let sw_v = self.fpu.as_ref().unwrap().sw;
                let sw = self.b.use_var(sw_v);
                let sw = self.b.ins().band_imm_s(sw, 0x7f00);
                self.b.def_var(sw_v, sw);
            }
            X::Ffree | X::Ffreep => {
                let i = Self::sti(ins, 0);
                self.set_tag(i, false);
                if m == X::Ffreep {
                    self.fpop();
                }
            }
            X::Fincstp | X::Fdecstp => {
                let delta = self.fpu.as_ref().unwrap().delta;
                self.set_delta(if m == X::Fincstp { delta + 1 } else { delta - 1 });
            }
            X::Fcmovb | X::Fcmove | X::Fcmovbe | X::Fcmovu | X::Fcmovnb | X::Fcmovne | X::Fcmovnbe | X::Fcmovnu => {
                let cc = match m {
                    X::Fcmovb => ConditionCode::b,
                    X::Fcmove => ConditionCode::e,
                    X::Fcmovbe => ConditionCode::be,
                    X::Fcmovu => ConditionCode::p,
                    X::Fcmovnb => ConditionCode::ae,
                    X::Fcmovne => ConditionCode::ne,
                    X::Fcmovnbe => ConditionCode::a,
                    _ => ConditionCode::np,
                };
                let c = self.cond(cc);
                let src = self.fsrc(ins);
                let old = self.st(0);
                let v = self.b.ins().select(c, src, old);
                self.set_st(0, v);
            }
            X::Fsin | X::Fcos | X::F2xm1 => {
                let x = self.st(0);
                let h = match m {
                    X::Fsin => helpers::SIN,
                    X::Fcos => helpers::COS,
                    _ => helpers::F2XM1,
                };
                let v = self.call_f64(h, &[x]);
                self.set_st(0, v);
                self.clear_c2();
            }
            X::Fsincos => {
                let x = self.st(0);
                let s = self.call_f64(helpers::SIN, &[x]);
                let c = self.call_f64(helpers::COS, &[x]);
                self.set_st(0, s);
                self.fpush(c);
                self.clear_c2();
            }
            X::Fptan => {
                let x = self.st(0);
                let t = self.call_f64(helpers::TAN, &[x]);
                self.set_st(0, t);
                let one = self.b.ins().f64const(1.0);
                self.fpush(one);
                self.clear_c2();
            }
            X::Fpatan | X::Fyl2x | X::Fyl2xp1 => {
                let x = self.st(0);
                let y = self.st(1);
                let v = match m {
                    X::Fpatan => self.call_f64(helpers::ATAN2, &[y, x]),
                    X::Fyl2x => self.call_f64(helpers::YL2X, &[x, y]),
                    _ => self.call_f64(helpers::YL2XP1, &[x, y]),
                };
                self.set_st(1, v);
                self.fpop();
            }
            X::Fscale => {
                let x = self.st(0);
                let y = self.st(1);
                let v = self.call_f64(helpers::SCALE, &[x, y]);
                self.set_st(0, v);
            }
            X::Fprem | X::Fprem1 => {
                let a = self.st(0);
                let b = self.st(1);
                let (h, hc) = if m == X::Fprem {
                    (helpers::FPREM, helpers::FPREM_CC)
                } else {
                    (helpers::FPREM1, helpers::FPREM1_CC)
                };
                let r = self.call_f64(h, &[a, b]);
                let cc = self.call_f64(hc, &[a, b]);
                self.set_st(0, r);
                self.set_cc(cc);
            }
            _ => return false,
        }
        true
    }

    fn clear_c2(&mut self) {
        let sw_v = self.fpu.as_ref().unwrap().sw;
        let sw = self.b.use_var(sw_v);
        let sw = self.b.ins().band_imm_s(sw, i64::from(!C2 & 0xffff));
        self.b.def_var(sw_v, sw);
    }

    fn farith(&mut self, ins: &Instruction, op: Arith) {
        let (dst, src) = if ins.op_kind(0) == OpKind::Memory {
            (0, self.fload_mem(ins))
        } else if ins.op_count() == 2 {
            let d = Self::sti(ins, 0);
            let s = Self::sti(ins, 1);
            (d, self.st(s))
        } else {
            (1, self.st(0))
        };
        let a = self.st(dst);
        let v = match op {
            Arith::Add => self.b.ins().fadd(a, src),
            Arith::Sub => self.b.ins().fsub(a, src),
            Arith::SubR => self.b.ins().fsub(src, a),
            Arith::Mul => self.b.ins().fmul(a, src),
            Arith::Div => self.b.ins().fdiv(a, src),
            Arith::DivR => self.b.ins().fdiv(src, a),
        };
        self.set_st(dst, v);
        if matches!(
            ins.mnemonic(),
            Mnemonic::Faddp | Mnemonic::Fsubp | Mnemonic::Fsubrp | Mnemonic::Fmulp | Mnemonic::Fdivp | Mnemonic::Fdivrp
        ) {
            self.fpop();
        }
    }
}
