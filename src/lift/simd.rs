//! MMX, SSE and SSE2.
//!
//! MMX and XMM registers stay in the `Cpu`; every instruction loads its
//! operands and stores its result. MMX operands are processed as the low
//! half of a 128-bit vector. MMX registers do not alias the x87 registers.

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::types::{
    F32, F32X4, F64, F64X2, I8, I8X16, I16, I16X8, I32, I32X4, I64, I64X2,
};
use cranelift_codegen::ir::{ConstantData, Endianness, InstBuilder, MemFlagsData, Type, Value};
use cranelift_module::Module;
use iced_x86::{Instruction, Mnemonic, OpKind, Register};

use super::cfg::{AF, CF, OF, PF, SF, ZF};
use super::translate::{OFF_FPU_TAGS, OFF_MM, OFF_MXCSR, OFF_XMM, Tr};

/// Accesses to the vector registers in the `Cpu` (no alignment promise).
fn vflags() -> MemFlagsData {
    MemFlagsData::new().with_notrap()
}

/// Lane-order-preserving reinterpretation between vector types.
fn le() -> MemFlagsData {
    MemFlagsData::new().with_endianness(Endianness::Little)
}

fn vec_reg(r: Register) -> Option<(i32, bool)> {
    if r.is_xmm() {
        Some((OFF_XMM + 16 * (r as i32 - Register::XMM0 as i32), false))
    } else if r.is_mm() {
        Some((OFF_MM + 8 * (r as i32 - Register::MM0 as i32), true))
    } else {
        None
    }
}

#[derive(Clone, Copy)]
enum FOp {
    Add,
    Sub,
    Mul,
    Div,
    Min,
    Max,
    Sqrt,
    Rcp,
    Rsqrt,
}

impl<'a, M: Module> Tr<'a, M> {
    fn vcast(&mut self, ty: Type, v: Value) -> Value {
        if self.b.func.dfg.value_type(v) == ty { v } else { self.b.ins().bitcast(ty, le(), v) }
    }

    /// Operand `n` as a 128-bit vector of type `ty`; 64-bit (MMX) operands
    /// occupy the low half with the high half zero.
    fn vget(&mut self, ins: &Instruction, n: u32, ty: Type, mmx: bool) -> Value {
        let v = match ins.op_kind(n) {
            OpKind::Register => {
                let (off, is_mm) = vec_reg(ins.op_register(n)).expect("vector register");
                if is_mm {
                    let x = self.b.ins().load(I64, vflags(), self.cpu, off);
                    self.b.ins().scalar_to_vector(I64X2, x)
                } else {
                    self.b.ins().load(I8X16, vflags(), self.cpu, off)
                }
            }
            _ => {
                let ea = self.ea(ins);
                if mmx {
                    let x = self.gload(I64, ea);
                    self.b.ins().scalar_to_vector(I64X2, x)
                } else {
                    self.gload(I8X16, ea)
                }
            }
        };
        self.vcast(ty, v)
    }

    fn vput(&mut self, ins: &Instruction, n: u32, v: Value, mmx: bool) {
        let low = |t: &mut Self, v: Value| {
            let q = t.vcast(I64X2, v);
            t.b.ins().extractlane(q, 0)
        };
        match ins.op_kind(n) {
            OpKind::Register => {
                let (off, is_mm) = vec_reg(ins.op_register(n)).expect("vector register");
                if is_mm {
                    let x = low(self, v);
                    self.b.ins().store(vflags(), x, self.cpu, off);
                } else {
                    let x = self.vcast(I8X16, v);
                    self.b.ins().store(vflags(), x, self.cpu, off);
                }
            }
            _ => {
                let ea = self.ea(ins);
                if mmx {
                    let x = low(self, v);
                    self.gstore(x, ea);
                } else {
                    let x = self.vcast(I8X16, v);
                    self.gstore(x, ea);
                }
            }
        }
    }

    /// Scalar float operand: lane 0 of a register or a memory value.
    fn sget(&mut self, ins: &Instruction, n: u32, fty: Type) -> Value {
        if ins.op_kind(n) == OpKind::Memory {
            let ea = self.ea(ins);
            self.gload(fty, ea)
        } else {
            let vty = if fty == F32 { F32X4 } else { F64X2 };
            let v = self.vget(ins, n, vty, false);
            self.b.ins().extractlane(v, 0)
        }
    }

    fn shuffle_bytes(&mut self, a: Value, b: Value, mask: [u8; 16]) -> Value {
        let a = self.vcast(I8X16, a);
        let b = self.vcast(I8X16, b);
        let imm = self.b.func.dfg.immediates.push(ConstantData::from(&mask[..]));
        self.b.ins().shuffle(a, b, imm)
    }

    fn fop(&mut self, op: FOp, a: Value, b: Value) -> Value {
        let ty = self.b.func.dfg.value_type(a);
        match op {
            FOp::Add => self.b.ins().fadd(a, b),
            FOp::Sub => self.b.ins().fsub(a, b),
            FOp::Mul => self.b.ins().fmul(a, b),
            FOp::Div => self.b.ins().fdiv(a, b),
            // x86 min/max return the second operand on NaN or equal zeros.
            FOp::Min | FOp::Max => {
                let cc = if matches!(op, FOp::Min) { FloatCC::LessThan } else { FloatCC::GreaterThan };
                let c = self.b.ins().fcmp(cc, a, b);
                if ty.is_vector() {
                    let c = self.vcast(ty, c);
                    self.b.ins().bitselect(c, a, b)
                } else {
                    self.b.ins().select(c, a, b)
                }
            }
            FOp::Sqrt => self.b.ins().sqrt(b),
            FOp::Rcp | FOp::Rsqrt => {
                let one = if ty.lane_type() == F32 {
                    self.b.ins().f32const(1.0)
                } else {
                    self.b.ins().f64const(1.0)
                };
                let one = if ty.is_vector() { self.b.ins().splat(ty, one) } else { one };
                let d = if matches!(op, FOp::Rsqrt) { self.b.ins().sqrt(b) } else { b };
                self.b.ins().fdiv(one, d)
            }
        }
    }

    fn sse_cmp_cc(imm: u64) -> FloatCC {
        match imm & 7 {
            0 => FloatCC::Equal,
            1 => FloatCC::LessThan,
            2 => FloatCC::LessThanOrEqual,
            3 => FloatCC::Unordered,
            4 => FloatCC::NotEqual,
            5 => FloatCC::UnorderedOrGreaterThanOrEqual,
            6 => FloatCC::UnorderedOrGreaterThan,
            _ => FloatCC::Ordered,
        }
    }

    /// Lane mask of an SSE compare predicate. The host backend compares
    /// vectors only with ordered conditions, so the unordered predicates are
    /// built from their ordered complements.
    fn vector_fcmp(&mut self, imm: u64, a: Value, b: Value) -> Value {
        let (cc, negate) = match imm & 7 {
            0 => (FloatCC::Equal, false),
            1 => (FloatCC::LessThan, false),
            2 => (FloatCC::LessThanOrEqual, false),
            3 => (FloatCC::Ordered, true),
            4 => (FloatCC::Equal, true),
            5 => (FloatCC::LessThan, true),
            6 => (FloatCC::LessThanOrEqual, true),
            _ => (FloatCC::Ordered, false),
        };
        let v = if cc == FloatCC::Ordered {
            let x = self.b.ins().fcmp(FloatCC::Equal, a, a);
            let y = self.b.ins().fcmp(FloatCC::Equal, b, b);
            self.b.ins().band(x, y)
        } else {
            self.b.ins().fcmp(cc, a, b)
        };
        if negate { self.b.ins().bnot(v) } else { v }
    }

    /// Rounds by the MXCSR rounding-control field.
    fn round_mxcsr(&mut self, x: Value) -> Value {
        let csr = self.cpu_load(I32, OFF_MXCSR);
        let rc = self.b.ins().ushr_imm_s(csr, 13);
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

    /// Float to `i32`; NaN and out-of-range give 0x80000000.
    fn float_to_i32(&mut self, x: Value, truncate: bool) -> Value {
        let x = if self.b.func.dfg.value_type(x) == F32 { self.b.ins().fpromote(F64, x) } else { x };
        let r = if truncate { self.b.ins().trunc(x) } else { self.round_mxcsr(x) };
        let lo = self.b.ins().f64const(-2147483648.0);
        let hi = self.b.ins().f64const(2147483648.0);
        let ge = self.b.ins().fcmp(FloatCC::GreaterThanOrEqual, r, lo);
        let lt = self.b.ins().fcmp(FloatCC::LessThan, r, hi);
        let ok = self.b.ins().band(ge, lt);
        let v = self.b.ins().fcvt_to_sint_sat(I32, r);
        let indefinite = self.k(I32, 0x8000_0000);
        self.b.ins().select(ok, v, indefinite)
    }

    /// Lane type of an integer SIMD instruction from its mnemonic suffix.
    fn int_lane(m: Mnemonic) -> Type {
        match m {
            Mnemonic::Packsswb | Mnemonic::Packuswb => return I16X8,
            Mnemonic::Packssdw => return I32X4,
            _ => {}
        }
        let name = format!("{m:?}");
        let tail = name.as_str();
        if tail.ends_with("qdq") || tail.ends_with('q') {
            I64X2
        } else if tail.ends_with('d') {
            I32X4
        } else if tail.ends_with('w') {
            I16X8
        } else {
            I8X16
        }
    }

    /// Translates an MMX/SSE/SSE2 instruction; false if unsupported.
    pub(super) fn simd(&mut self, ins: &Instruction) -> bool {
        use Mnemonic as X;
        let m = ins.mnemonic();
        let mmx = (0..ins.op_count())
            .any(|n| ins.op_kind(n) == OpKind::Register && ins.op_register(n).is_mm());
        let xmm = (0..ins.op_count())
            .any(|n| ins.op_kind(n) == OpKind::Register && ins.op_register(n).is_xmm());
        // Instructions mixing MMX and XMM registers are not handled here.
        if mmx && xmm && !matches!(m, X::Movq2dq | X::Movdq2q) {
            return false;
        }
        match m {
            X::Emms => {
                if let Some(fpu) = &self.fpu {
                    let tags_v = fpu.tags;
                    let zero = self.b.ins().iconst(I8, 0);
                    self.b.def_var(tags_v, zero);
                } else {
                    let zero = self.b.ins().iconst(I8, 0);
                    self.cpu_store(zero, OFF_FPU_TAGS);
                }
            }
            X::Ldmxcsr => {
                let ea = self.ea(ins);
                let v = self.gload(I32, ea);
                self.cpu_store(v, OFF_MXCSR);
            }
            X::Stmxcsr => {
                let v = self.cpu_load(I32, OFF_MXCSR);
                let ea = self.ea(ins);
                self.gstore(v, ea);
            }
            X::Movaps | X::Movups | X::Movapd | X::Movupd | X::Movdqa | X::Movdqu | X::Movntps | X::Movntpd
            | X::Movntdq | X::Movntq | X::Lddqu => {
                let v = self.vget(ins, 1, I8X16, mmx);
                self.vput(ins, 0, v, mmx);
            }
            X::Movnti => {
                let v = self.get_reg(ins.op_register(1));
                let ea = self.ea(ins);
                self.gstore(v, ea);
            }
            X::Movss | X::Movsd => {
                let (fty, vty) = if m == X::Movss { (F32, F32X4) } else { (F64, F64X2) };
                match (ins.op_kind(0), ins.op_kind(1)) {
                    (OpKind::Register, OpKind::Register) => {
                        let d = self.vget(ins, 0, vty, false);
                        let s = self.sget(ins, 1, fty);
                        let v = self.b.ins().insertlane(d, s, 0);
                        self.vput(ins, 0, v, false);
                    }
                    (OpKind::Register, _) => {
                        let s = self.sget(ins, 1, fty);
                        let v = self.b.ins().scalar_to_vector(vty, s);
                        self.vput(ins, 0, v, false);
                    }
                    _ => {
                        let s = self.sget(ins, 1, fty);
                        let ea = self.ea(ins);
                        self.gstore(s, ea);
                    }
                }
            }
            X::Movlps | X::Movlpd | X::Movhps | X::Movhpd => {
                let lane = u8::from(matches!(m, X::Movhps | X::Movhpd));
                if ins.op_kind(0) == OpKind::Register {
                    let d = self.vget(ins, 0, I64X2, false);
                    let ea = self.ea(ins);
                    let x = self.gload(I64, ea);
                    let v = self.b.ins().insertlane(d, x, lane);
                    self.vput(ins, 0, v, false);
                } else {
                    let s = self.vget(ins, 1, I64X2, false);
                    let x = self.b.ins().extractlane(s, lane);
                    let ea = self.ea(ins);
                    self.gstore(x, ea);
                }
            }
            X::Movlhps | X::Movhlps => {
                let d = self.vget(ins, 0, I64X2, false);
                let s = self.vget(ins, 1, I64X2, false);
                let v = if m == X::Movlhps {
                    let x = self.b.ins().extractlane(s, 0);
                    self.b.ins().insertlane(d, x, 1)
                } else {
                    let x = self.b.ins().extractlane(s, 1);
                    self.b.ins().insertlane(d, x, 0)
                };
                self.vput(ins, 0, v, false);
            }
            X::Movd => {
                if ins.op_register(0).is_mm() || ins.op_register(0).is_xmm() {
                    let x = match ins.op_kind(1) {
                        OpKind::Register => self.get_reg(ins.op_register(1)),
                        _ => {
                            let ea = self.ea(ins);
                            self.gload(I32, ea)
                        }
                    };
                    let v = self.b.ins().scalar_to_vector(I32X4, x);
                    self.vput(ins, 0, v, mmx);
                } else {
                    let v = self.vget(ins, 1, I32X4, mmx);
                    let x = self.b.ins().extractlane(v, 0);
                    match ins.op_kind(0) {
                        OpKind::Register => self.set_reg(ins.op_register(0), x),
                        _ => {
                            let ea = self.ea(ins);
                            self.gstore(x, ea);
                        }
                    }
                }
            }
            X::Movq | X::Movq2dq | X::Movdq2q => {
                // 64-bit move; an XMM destination register has its high half cleared.
                let x = if ins.op_kind(1) == OpKind::Memory {
                    let ea = self.ea(ins);
                    self.gload(I64, ea)
                } else {
                    let v = self.vget(ins, 1, I64X2, ins.op_register(1).is_mm());
                    self.b.ins().extractlane(v, 0)
                };
                if ins.op_kind(0) == OpKind::Memory {
                    let ea = self.ea(ins);
                    self.gstore(x, ea);
                } else {
                    let v = self.b.ins().scalar_to_vector(I64X2, x);
                    self.vput(ins, 0, v, ins.op_register(0).is_mm());
                }
            }
            X::Addps | X::Subps | X::Mulps | X::Divps | X::Minps | X::Maxps | X::Sqrtps | X::Rcpps
            | X::Rsqrtps | X::Addpd | X::Subpd | X::Mulpd | X::Divpd | X::Minpd | X::Maxpd | X::Sqrtpd => {
                let ty = if format!("{m:?}").ends_with("pd") { F64X2 } else { F32X4 };
                let a = self.vget(ins, 0, ty, false);
                let b = self.vget(ins, 1, ty, false);
                let v = self.fop(Self::fop_of(m), a, b);
                self.vput(ins, 0, v, false);
            }
            X::Addss | X::Subss | X::Mulss | X::Divss | X::Minss | X::Maxss | X::Sqrtss | X::Rcpss | X::Rsqrtss
            | X::Addsd | X::Subsd | X::Mulsd | X::Divsd | X::Minsd | X::Maxsd | X::Sqrtsd => {
                let (fty, vty) = if format!("{m:?}").ends_with("sd") { (F64, F64X2) } else { (F32, F32X4) };
                let d = self.vget(ins, 0, vty, false);
                let a = self.b.ins().extractlane(d, 0);
                let b = self.sget(ins, 1, fty);
                let r = self.fop(Self::fop_of(m), a, b);
                let v = self.b.ins().insertlane(d, r, 0);
                self.vput(ins, 0, v, false);
            }
            X::Andps | X::Andpd | X::Orps | X::Orpd | X::Xorps | X::Xorpd | X::Andnps | X::Andnpd | X::Pand
            | X::Por | X::Pxor | X::Pandn => {
                let a = self.vget(ins, 0, I8X16, mmx);
                let b = self.vget(ins, 1, I8X16, mmx);
                let v = match m {
                    X::Andps | X::Andpd | X::Pand => self.b.ins().band(a, b),
                    X::Orps | X::Orpd | X::Por => self.b.ins().bor(a, b),
                    X::Xorps | X::Xorpd | X::Pxor => self.b.ins().bxor(a, b),
                    _ => self.b.ins().band_not(b, a),
                };
                self.vput(ins, 0, v, mmx);
            }
            X::Cmpps | X::Cmppd => {
                let ty = if m == X::Cmppd { F64X2 } else { F32X4 };
                let a = self.vget(ins, 0, ty, false);
                let b = self.vget(ins, 1, ty, false);
                let v = self.vector_fcmp(ins.immediate(2), a, b);
                self.vput(ins, 0, v, false);
            }
            X::Cvtdq2pd => {
                let x = self.vget(ins, 1, I32X4, false);
                let x = self.b.ins().swiden_low(x);
                let v = self.b.ins().fcvt_from_sint(F64X2, x);
                self.vput(ins, 0, v, false);
            }
            X::Cmpss | X::Cmpsd => {
                let (fty, vty, ity) = if m == X::Cmpsd { (F64, F64X2, I64) } else { (F32, F32X4, I32) };
                let d = self.vget(ins, 0, vty, false);
                let a = self.b.ins().extractlane(d, 0);
                let b = self.sget(ins, 1, fty);
                let c = self.b.ins().fcmp(Self::sse_cmp_cc(ins.immediate(2)), a, b);
                let c = self.b.ins().uextend(ity, c);
                let mask = self.b.ins().ineg(c);
                let mask = self.b.ins().bitcast(fty, MemFlagsData::new(), mask);
                let v = self.b.ins().insertlane(d, mask, 0);
                self.vput(ins, 0, v, false);
            }
            X::Comiss | X::Ucomiss | X::Comisd | X::Ucomisd => {
                let fty = if matches!(m, X::Comisd | X::Ucomisd) { F64 } else { F32 };
                let a = self.sget(ins, 0, fty);
                let b = self.sget(ins, 1, fty);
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
            X::Cvtsi2ss | X::Cvtsi2sd => {
                let (fty, vty) = if m == X::Cvtsi2ss { (F32, F32X4) } else { (F64, F64X2) };
                let x = match ins.op_kind(1) {
                    OpKind::Register => self.get_reg(ins.op_register(1)),
                    _ => {
                        let ea = self.ea(ins);
                        self.gload(I32, ea)
                    }
                };
                let f = self.b.ins().fcvt_from_sint(fty, x);
                let d = self.vget(ins, 0, vty, false);
                let v = self.b.ins().insertlane(d, f, 0);
                self.vput(ins, 0, v, false);
            }
            X::Cvttss2si | X::Cvtss2si | X::Cvttsd2si | X::Cvtsd2si => {
                if ins.op_register(0).size() != 4 {
                    return false;
                }
                let fty = if matches!(m, X::Cvttsd2si | X::Cvtsd2si) { F64 } else { F32 };
                let x = self.sget(ins, 1, fty);
                let v = self.float_to_i32(x, matches!(m, X::Cvttss2si | X::Cvttsd2si));
                self.set_reg(ins.op_register(0), v);
            }
            X::Cvtss2sd | X::Cvtsd2ss => {
                let (sty, dty, dvty) =
                    if m == X::Cvtss2sd { (F32, F64, F64X2) } else { (F64, F32, F32X4) };
                let x = self.sget(ins, 1, sty);
                let f = if m == X::Cvtss2sd { self.b.ins().fpromote(dty, x) } else { self.b.ins().fdemote(dty, x) };
                let d = self.vget(ins, 0, dvty, false);
                let v = self.b.ins().insertlane(d, f, 0);
                self.vput(ins, 0, v, false);
            }
            X::Cvtdq2ps => {
                let x = self.vget(ins, 1, I32X4, false);
                let v = self.b.ins().fcvt_from_sint(F32X4, x);
                self.vput(ins, 0, v, false);
            }
            X::Cvttps2dq | X::Cvtps2dq => {
                let x = self.vget(ins, 1, F32X4, false);
                let x = if m == X::Cvtps2dq { self.b.ins().nearest(x) } else { x };
                let v = self.b.ins().fcvt_to_sint_sat(I32X4, x);
                self.vput(ins, 0, v, false);
            }
            X::Cvtps2pd => {
                let x = self.vget(ins, 1, F32X4, false);
                let v = self.b.ins().fvpromote_low(x);
                self.vput(ins, 0, v, false);
            }
            X::Cvtpd2ps => {
                let x = self.vget(ins, 1, F64X2, false);
                let v = self.b.ins().fvdemote(x);
                self.vput(ins, 0, v, false);
            }
            X::Shufps => {
                let imm = ins.immediate(2) as u8;
                let a = self.vget(ins, 0, I8X16, false);
                let b = self.vget(ins, 1, I8X16, false);
                let lanes = [imm & 3, (imm >> 2) & 3, 16 / 4 + ((imm >> 4) & 3), 16 / 4 + ((imm >> 6) & 3)];
                let v = self.shuffle_lanes(a, b, 4, &lanes);
                self.vput(ins, 0, v, false);
            }
            X::Shufpd => {
                let imm = ins.immediate(2) as u8;
                let a = self.vget(ins, 0, I8X16, false);
                let b = self.vget(ins, 1, I8X16, false);
                let v = self.shuffle_lanes(a, b, 8, &[imm & 1, 2 + ((imm >> 1) & 1)]);
                self.vput(ins, 0, v, false);
            }
            X::Pshufd | X::Pshufw | X::Pshuflw | X::Pshufhw => {
                let imm = ins.immediate(2) as u8;
                let s = self.vget(ins, 1, I8X16, mmx);
                let pick = |i: u8| (imm >> (2 * i)) & 3;
                let v = match m {
                    X::Pshufd => self.shuffle_lanes(s, s, 4, &[pick(0), pick(1), pick(2), pick(3)]),
                    X::Pshufw | X::Pshuflw => {
                        self.shuffle_lanes(s, s, 2, &[pick(0), pick(1), pick(2), pick(3), 4, 5, 6, 7])
                    }
                    _ => self.shuffle_lanes(
                        s,
                        s,
                        2,
                        &[0, 1, 2, 3, 4 + pick(0), 4 + pick(1), 4 + pick(2), 4 + pick(3)],
                    ),
                };
                self.vput(ins, 0, v, mmx);
            }
            X::Unpcklps | X::Unpckhps | X::Unpcklpd | X::Unpckhpd | X::Punpcklbw | X::Punpcklwd | X::Punpckldq
            | X::Punpcklqdq | X::Punpckhbw | X::Punpckhwd | X::Punpckhdq | X::Punpckhqdq => {
                let size: u8 = match m {
                    X::Punpcklbw | X::Punpckhbw => 1,
                    X::Punpcklwd | X::Punpckhwd => 2,
                    X::Unpcklps | X::Unpckhps | X::Punpckldq | X::Punpckhdq => 4,
                    _ => 8,
                };
                let high = matches!(
                    m,
                    X::Unpckhps | X::Unpckhpd | X::Punpckhbw | X::Punpckhwd | X::Punpckhdq | X::Punpckhqdq
                );
                let width: u8 = if mmx { 8 } else { 16 };
                let a = self.vget(ins, 0, I8X16, mmx);
                let b = self.vget(ins, 1, I8X16, mmx);
                let half_lanes = width / 2 / size;
                let first = if high { half_lanes } else { 0 };
                let mut lanes = Vec::new();
                for i in 0..half_lanes {
                    lanes.push(first + i);
                    lanes.push(16 / size + first + i);
                }
                let v = self.shuffle_lanes(a, b, size, &lanes);
                self.vput(ins, 0, v, mmx);
            }
            X::Packsswb | X::Packssdw | X::Packuswb => {
                let ty = Self::int_lane(m);
                let a = self.vget(ins, 0, ty, mmx);
                let b = self.vget(ins, 1, ty, mmx);
                let v = if m == X::Packuswb { self.b.ins().unarrow(a, b) } else { self.b.ins().snarrow(a, b) };
                let v = if mmx {
                    self.shuffle_bytes(v, v, [0, 1, 2, 3, 8, 9, 10, 11, 0, 0, 0, 0, 0, 0, 0, 0])
                } else {
                    v
                };
                self.vput(ins, 0, v, mmx);
            }
            X::Paddb | X::Paddw | X::Paddd | X::Paddq | X::Psubb | X::Psubw | X::Psubd | X::Psubq | X::Paddsb
            | X::Paddsw | X::Paddusb | X::Paddusw | X::Psubsb | X::Psubsw | X::Psubusb | X::Psubusw | X::Pmullw
            | X::Pcmpeqb | X::Pcmpeqw | X::Pcmpeqd | X::Pcmpgtb | X::Pcmpgtw | X::Pcmpgtd | X::Pminub | X::Pmaxub
            | X::Pminsw | X::Pmaxsw | X::Pavgb | X::Pavgw => {
                let ty = Self::int_lane(m);
                let a = self.vget(ins, 0, ty, mmx);
                let b = self.vget(ins, 1, ty, mmx);
                let i = self.b.ins();
                let v = match m {
                    X::Paddb | X::Paddw | X::Paddd | X::Paddq => i.iadd(a, b),
                    X::Psubb | X::Psubw | X::Psubd | X::Psubq => i.isub(a, b),
                    X::Paddsb | X::Paddsw => i.sadd_sat(a, b),
                    X::Paddusb | X::Paddusw => i.uadd_sat(a, b),
                    X::Psubsb | X::Psubsw => i.ssub_sat(a, b),
                    X::Psubusb | X::Psubusw => i.usub_sat(a, b),
                    X::Pmullw => i.imul(a, b),
                    X::Pcmpeqb | X::Pcmpeqw | X::Pcmpeqd => i.icmp(IntCC::Equal, a, b),
                    X::Pcmpgtb | X::Pcmpgtw | X::Pcmpgtd => i.icmp(IntCC::SignedGreaterThan, a, b),
                    X::Pminub => i.umin(a, b),
                    X::Pmaxub => i.umax(a, b),
                    X::Pminsw => i.smin(a, b),
                    X::Pmaxsw => i.smax(a, b),
                    _ => i.avg_round(a, b),
                };
                self.vput(ins, 0, v, mmx);
            }
            X::Pmulhw | X::Pmulhuw => {
                let a = self.vget(ins, 0, I16X8, mmx);
                let b = self.vget(ins, 1, I16X8, mmx);
                let signed = m == X::Pmulhw;
                let half = |t: &mut Self, v: Value, high: bool| match (signed, high) {
                    (true, false) => t.b.ins().swiden_low(v),
                    (true, true) => t.b.ins().swiden_high(v),
                    (false, false) => t.b.ins().uwiden_low(v),
                    (false, true) => t.b.ins().uwiden_high(v),
                };
                let (al, ah) = (half(self, a, false), half(self, a, true));
                let (bl, bh) = (half(self, b, false), half(self, b, true));
                let pl = self.b.ins().imul(al, bl);
                let ph = self.b.ins().imul(ah, bh);
                let pl = self.b.ins().ushr_imm_s(pl, 16);
                let ph = self.b.ins().ushr_imm_s(ph, 16);
                // Each lane now holds 16 significant bits: keep the low half of each.
                let v = self.shuffle_lanes(pl, ph, 2, &[0, 2, 4, 6, 8, 10, 12, 14]);
                self.vput(ins, 0, v, mmx);
            }
            X::Pmaddwd => {
                // Signed 16-bit products, adjacent pairs summed into 32-bit
                // lanes (wrapping, as 0x8000 * 0x8000 * 2 does on x86).
                let a = self.vget(ins, 0, I16X8, mmx);
                let b = self.vget(ins, 1, I16X8, mmx);
                let al = self.b.ins().swiden_low(a);
                let ah = self.b.ins().swiden_high(a);
                let bl = self.b.ins().swiden_low(b);
                let bh = self.b.ins().swiden_high(b);
                let pl = self.b.ins().imul(al, bl);
                let ph = self.b.ins().imul(ah, bh);
                let v = self.b.ins().iadd_pairwise(pl, ph);
                self.vput(ins, 0, v, mmx);
            }
            X::Psllw | X::Pslld | X::Psllq | X::Psrlw | X::Psrld | X::Psrlq | X::Psraw | X::Psrad => {
                let ty = Self::int_lane(m);
                let bits = ty.lane_bits();
                let a = self.vget(ins, 0, ty, mmx);
                let count = match ins.op_kind(1) {
                    OpKind::Immediate8 => self.k(I64, ins.immediate(1)),
                    _ => {
                        let c = self.vget(ins, 1, I64X2, mmx);
                        self.b.ins().extractlane(c, 0)
                    }
                };
                let arith = matches!(m, X::Psraw | X::Psrad);
                let big = self.b.ins().icmp_imm_s(IntCC::UnsignedGreaterThan, count, i64::from(bits - 1));
                let max = self.k(I64, u64::from(bits - 1));
                let amt = if arith { self.b.ins().select(big, max, count) } else { count };
                let amt = self.b.ins().ireduce(I32, amt);
                let v = match m {
                    X::Psllw | X::Pslld | X::Psllq => self.b.ins().ishl(a, amt),
                    X::Psraw | X::Psrad => self.b.ins().sshr(a, amt),
                    _ => self.b.ins().ushr(a, amt),
                };
                let v = if arith {
                    v
                } else {
                    let zero = self.b.ins().iconst(I64, 0);
                    let zero = self.b.ins().splat(I64X2, zero);
                    let zero = self.vcast(ty, zero);
                    self.b.ins().select(big, zero, v)
                };
                self.vput(ins, 0, v, mmx);
            }
            X::Pslldq | X::Psrldq => {
                let n = ins.immediate(1).min(16) as u8;
                let a = self.vget(ins, 0, I8X16, false);
                let zero = self.b.ins().iconst(I64, 0);
                let zero = self.b.ins().splat(I64X2, zero);
                let mut mask = [0u8; 16];
                for (i, slot) in mask.iter_mut().enumerate() {
                    let i = i as u8;
                    *slot = if m == X::Pslldq {
                        if i >= n { i - n } else { 16 }
                    } else if i + n < 16 {
                        i + n
                    } else {
                        16
                    };
                }
                let v = self.shuffle_bytes(a, zero, mask);
                self.vput(ins, 0, v, false);
            }
            X::Movmskps | X::Movmskpd | X::Pmovmskb => {
                let ty = match m {
                    X::Movmskps => I32X4,
                    X::Movmskpd => I64X2,
                    _ => I8X16,
                };
                let v = self.vget(ins, 1, ty, mmx);
                let bits = self.b.ins().vhigh_bits(I32, v);
                let bits = if mmx { self.b.ins().band_imm_s(bits, 0xff) } else { bits };
                self.set_reg(ins.op_register(0), bits);
            }
            X::Pextrw => {
                if ins.op_kind(0) != OpKind::Register || ins.op_register(0).size() != 4 {
                    return false;
                }
                let lanes: u64 = if mmx { 4 } else { 8 };
                let v = self.vget(ins, 1, I16X8, mmx);
                let x = self.b.ins().extractlane(v, (ins.immediate(2) % lanes) as u8);
                let x = self.b.ins().uextend(I32, x);
                self.set_reg(ins.op_register(0), x);
            }
            X::Pinsrw => {
                let lanes: u64 = if mmx { 4 } else { 8 };
                let d = self.vget(ins, 0, I16X8, mmx);
                let x = match ins.op_kind(1) {
                    OpKind::Register => {
                        let r = self.get_reg(ins.op_register(1));
                        if self.b.func.dfg.value_type(r) == I16 { r } else { self.b.ins().ireduce(I16, r) }
                    }
                    _ => {
                        let ea = self.ea(ins);
                        self.gload(I16, ea)
                    }
                };
                let v = self.b.ins().insertlane(d, x, (ins.immediate(2) % lanes) as u8);
                self.vput(ins, 0, v, mmx);
            }
            _ => return false,
        }
        true
    }

    fn fop_of(m: Mnemonic) -> FOp {
        let name = format!("{m:?}");
        match &name[..name.len() - 2] {
            "Add" => FOp::Add,
            "Sub" => FOp::Sub,
            "Mul" => FOp::Mul,
            "Div" => FOp::Div,
            "Min" => FOp::Min,
            "Max" => FOp::Max,
            "Sqrt" => FOp::Sqrt,
            "Rcp" => FOp::Rcp,
            _ => FOp::Rsqrt,
        }
    }

    /// Builds a vector from lanes of `a` (indices `0..16/size`) and `b`
    /// (indices from `16/size`); missing lanes are taken from lane 0 of `a`.
    fn shuffle_lanes(&mut self, a: Value, b: Value, size: u8, lanes: &[u8]) -> Value {
        let mut mask = [0u8; 16];
        for (j, &lane) in lanes.iter().enumerate() {
            for t in 0..size {
                let idx = j * size as usize + t as usize;
                if idx < 16 {
                    mask[idx] = lane * size + t;
                }
            }
        }
        self.shuffle_bytes(a, b, mask)
    }
}
