//! x87 floating point.

use iced_x86::code_asm::*;

use super::{CODE, DATA, Machine, STACK_TOP, asm};
use crate::cpu::{EAX, EBX, ECX, EDX, ESP};

const X: u32 = DATA;
const Y: u32 = DATA + 8;
const OUT: u32 = DATA + 0x100;

fn out(m: &Machine, i: u32) -> f64 {
    m.rf64(OUT + 8 * i)
}

#[test]
fn loads_stores_and_arithmetic() {
    let mut m = Machine::new();
    m.wf64(X, 1.5);
    m.wf32(Y, -0.25);
    m.w16(DATA + 0x10, (-7i16) as u16);
    m.w32(DATA + 0x14, 100_000);
    m.w64(DATA + 0x18, (-5_000_000_000i64) as u64);
    m.run(|a| {
        a.fld(qword_ptr(X))?;
        a.fld(dword_ptr(Y))?;
        a.fadd_2(st0, st1)?; // st0 = 1.25
        a.fstp(qword_ptr(OUT))?;
        a.fild(word_ptr(DATA + 0x10))?;
        a.fmul(qword_ptr(X))?; // -10.5
        a.fstp(qword_ptr(OUT + 8))?;
        a.fild(dword_ptr(DATA + 0x14))?;
        a.fild(qword_ptr(DATA + 0x18))?;
        a.fdivp(st1, st0)?; // 100000 / -5e9
        a.fstp(dword_ptr(OUT + 16))?;
        a.fld(qword_ptr(X))?; // st0 = 1.5, st1 = 1.5
        a.fsub(dword_ptr(Y))?; // 1.75
        a.fisubr(dword_ptr(DATA + 0x14))?; // 100000 - 1.75
        a.fiadd(word_ptr(DATA + 0x10))?; // - 7
        a.fidiv(word_ptr(DATA + 0x10))?; // / -7
        a.fimul(dword_ptr(DATA + 0x14))?;
        a.fdivr(qword_ptr(X))?; // 1.5 / st0
        a.fstp(qword_ptr(OUT + 24))?;
        a.fstp(qword_ptr(OUT + 32))?; // the first 1.5
        a.ret()
    });
    assert_eq!(out(&m, 0), 1.25);
    assert_eq!(out(&m, 1), -10.5);
    assert_eq!(m.rf32(OUT + 16), (100_000.0f64 / -5e9) as f32);
    let v = ((100_000.0 - 1.75) - 7.0) / -7.0 * 100_000.0;
    assert_eq!(out(&m, 3), 1.5 / v);
    assert_eq!(out(&m, 4), 1.5);
    // Balanced stack: TOP back to 0 and every register empty.
    assert_eq!(m.cpu.fpu_top, 0);
    assert_eq!(m.cpu.fpu_tags, 0);
}

#[test]
fn register_forms_follow_intel_operand_order() {
    let mut m = Machine::new();
    m.wf64(X, 10.0);
    m.wf64(Y, 4.0);
    // DC E9 is `fsub st(1), st(0)`: st(1) = st(1) - st(0).
    let mut code = asm(CODE, |a| {
        a.fld(qword_ptr(X))?;
        a.fld(qword_ptr(Y))
    });
    code.extend_from_slice(&[0xdc, 0xe9]);
    code.extend(asm(CODE + code.len() as u32, |a| {
        a.fstp(qword_ptr(OUT))?; // 4
        a.fstp(qword_ptr(OUT + 8))?; // 10 - 4
        a.fld(qword_ptr(X))?;
        a.fld(qword_ptr(Y))?;
        a.fsubr_2(st0, st1)?; // st0 = st1 - st0 = 6
        a.fdivr_2(st1, st0)?; // st1 = st0 / st1 = 0.6
        a.fstp(qword_ptr(OUT + 16))?;
        a.fstp(qword_ptr(OUT + 24))?;
        a.fld(qword_ptr(X))?;
        a.fld(qword_ptr(Y))?;
        a.fsubrp(st1, st0)?; // st1 = st0 - st1 = -6, pop
        a.fld(qword_ptr(Y))?;
        a.fxch(st0, st1)?;
        a.fstp(qword_ptr(OUT + 32))?; // -6
        a.fchs()?;
        a.fabs()?;
        a.fsqrt()?;
        a.fstp(qword_ptr(OUT + 40))?; // 2
        a.ret()
    }));
    m.write(CODE, &code);
    let f = m.lift(&[(CODE, CODE + code.len() as u32)])[0];
    m.call(f, &[]);
    assert_eq!([out(&m, 0), out(&m, 1)], [4.0, 6.0]);
    assert_eq!([out(&m, 2), out(&m, 3)], [6.0, 0.6]);
    assert_eq!([out(&m, 4), out(&m, 5)], [-6.0, 2.0]);
    assert_eq!(m.cpu.fpu_top, 0);
}

#[test]
fn constants() {
    let mut m = Machine::new();
    m.run(|a| {
        a.fld1()?;
        a.fldz()?;
        a.fldpi()?;
        a.fldl2e()?;
        a.fldl2t()?;
        a.fldlg2()?;
        a.fldln2()?;
        for i in 0..7 {
            a.fstp(qword_ptr(OUT + 8 * i))?;
        }
        a.ret()
    });
    use std::f64::consts::*;
    let want = [LN_2, LOG10_2, LOG2_10, LOG2_E, PI, 0.0, 1.0];
    for (i, w) in want.iter().enumerate() {
        assert_eq!(out(&m, i as u32), *w, "constant {i}");
    }
}

#[test]
fn stack_crosses_blocks_and_loops() {
    let mut m = Machine::new();
    for i in 0..10 {
        m.wf64(DATA + 0x200 + 8 * i, f64::from(i) + 0.5);
    }
    m.run(|a| {
        let mut top = a.create_label();
        let mut big = a.create_label();
        let mut end = a.create_label();
        // Sum an array: the accumulator stays in ST0 across iterations.
        a.fldz()?;
        a.mov(ecx, 0)?;
        a.set_label(&mut top)?;
        a.fadd(qword_ptr(ecx * 8 + (DATA + 0x200)))?;
        a.inc(ecx)?;
        a.cmp(ecx, 10)?;
        a.jne(top)?;
        // Push in one block, pop in another.
        a.fld1()?;
        a.fcomip(st0, st1)?; // 1 < sum
        a.jb(big)?;
        a.fstp(qword_ptr(OUT))?;
        a.jmp(end)?;
        a.set_label(&mut big)?;
        a.fld(st0)?;
        a.faddp(st1, st0)?;
        a.fstp(qword_ptr(OUT))?;
        a.set_label(&mut end)?;
        a.ret()
    });
    assert_eq!(out(&m, 0), 2.0 * 50.0);
    assert_eq!(m.cpu.fpu_top, 0);
}

#[test]
fn float_results_cross_calls() {
    let mut m = Machine::new();
    m.wf64(X, 2.0);
    m.wf64(Y, 0.5);
    let callee = asm(CODE + 0x400, |a| {
        a.fld(qword_ptr(Y))?;
        a.fmul_2(st0, st0)?;
        a.ret()
    });
    m.write(CODE + 0x400, &callee);
    let caller = asm(CODE, |a| {
        a.fld(qword_ptr(X))?;
        a.call(u64::from(CODE + 0x400))?;
        // st0 = 0.25 from the callee, st1 = 2.0 from before the call.
        a.fsubp(st1, st0)?;
        a.ret()
    });
    m.write(CODE, &caller);
    let lifted =
        m.lift(&[(CODE, CODE + caller.len() as u32), (CODE + 0x400, CODE + 0x400 + callee.len() as u32)]);
    m.call(lifted[0], &[]);
    // The result is returned in ST0, as compilers return floats.
    assert_eq!(m.cpu.fpu_top, 7);
    assert_eq!(m.cpu.fpu[7], 1.75);
    assert_eq!(m.cpu.fpu_tags, 0x80);
}

#[test]
fn rounding_control_in_fistp_and_frndint() {
    let values = [2.5, -2.5, 1.7, -1.7, 0.5, -0.5, 3.0];
    let modes: [(u16, fn(f64) -> f64); 4] = [
        (0, f64::round_ties_even),
        (1, f64::floor),
        (2, f64::ceil),
        (3, f64::trunc),
    ];
    for (rc, reference) in modes {
        let mut m = Machine::new();
        m.w16(DATA + 0x40, 0x027f | rc << 10);
        m.run(|a| {
            a.fldcw(word_ptr(DATA + 0x40))?;
            for i in 0..values.len() as u32 {
                a.fld(qword_ptr(X + 0x80 + 8 * i))?;
                a.fist(dword_ptr(OUT + 4 * i))?;
                a.frndint()?;
                a.fstp(qword_ptr(OUT + 0x40 + 8 * i))?;
            }
            a.ret()
        });
        for (i, &v) in values.iter().enumerate() {
            m.wf64(X + 0x80 + 8 * i as u32, v);
        }
        let f = m.main.unwrap();
        m.call(f, &[]);
        for (i, &v) in values.iter().enumerate() {
            let want = reference(v);
            assert_eq!(m.r32(OUT + 4 * i as u32) as i32, want as i32, "fist {v} rc {rc}");
            assert_eq!(m.rf64(OUT + 0x40 + 8 * i as u32), want, "frndint {v} rc {rc}");
        }
    }
}

#[test]
fn ftol_truncates_through_the_control_word() {
    // The body of MSVC's _ftol: switch to truncation, store, restore.
    let mut m = Machine::new();
    m.wf64(X, -1234.99);
    m.run(|a| {
        a.fld(qword_ptr(X))?;
        a.push(ebp)?;
        a.mov(ebp, esp)?;
        a.add(esp, -12)?;
        a.fnstcw(word_ptr(ebp - 2))?;
        a.mov(ax, word_ptr(ebp - 2))?;
        a.or(ah, 0x0c)?;
        a.mov(word_ptr(ebp - 4), ax)?;
        a.fldcw(word_ptr(ebp - 4))?;
        a.fistp(qword_ptr(ebp - 12))?;
        a.fldcw(word_ptr(ebp - 2))?;
        a.mov(eax, dword_ptr(ebp - 12))?;
        a.mov(edx, dword_ptr(ebp - 8))?;
        a.leave()?;
        a.ret()
    });
    assert_eq!(m.cpu.regs[EAX] as i32, -1234);
    assert_eq!(m.cpu.regs[EDX], 0xffff_ffff);
    assert_eq!(m.cpu.fpu_control, 0x027f);
}

#[test]
fn integer_stores_out_of_range_give_indefinite() {
    let mut m = Machine::new();
    m.wf64(X, 3e9);
    m.wf64(Y, f64::NAN);
    m.wf64(DATA + 0x10, 40000.0);
    m.wf64(DATA + 0x18, -32768.4);
    m.run(|a| {
        a.fld(qword_ptr(X))?;
        a.fistp(dword_ptr(OUT))?;
        a.fld(qword_ptr(Y))?;
        a.fistp(qword_ptr(OUT + 8))?;
        a.fld(qword_ptr(DATA + 0x10))?;
        a.fistp(word_ptr(OUT + 16))?;
        a.fld(qword_ptr(DATA + 0x18))?;
        a.fistp(word_ptr(OUT + 18))?;
        a.ret()
    });
    assert_eq!(m.r32(OUT), 0x8000_0000);
    assert_eq!(m.r64(OUT + 8), 0x8000_0000_0000_0000);
    assert_eq!(m.r16(OUT + 16), 0x8000);
    assert_eq!(m.r16(OUT + 18) as i16, -32768);
}

#[test]
fn compare_with_status_word_and_sahf() {
    // (a, b) -> expected (a > b, a < b, a == b) via the MSVC patterns.
    let cases = [(1.0, 2.0), (2.0, 1.0), (3.0, 3.0), (f64::NAN, 1.0)];
    let mut m = Machine::new();
    m.run(|a| {
        let mut not_above = a.create_label();
        a.xor(ebx, ebx)?;
        a.xor(ecx, ecx)?;
        a.xor(edx, edx)?;
        // fcomp + fnstsw + test ah, 0x41: jnz when st0 <= mem or unordered.
        a.fld(qword_ptr(X))?;
        a.fcomp(qword_ptr(Y))?;
        a.fnstsw(ax)?;
        a.test(ah, 0x41)?;
        a.jne(not_above)?;
        a.mov(ebx, 1)?;
        a.set_label(&mut not_above)?;
        // fcompp + fnstsw + sahf + jb.
        a.fld(qword_ptr(Y))?;
        a.fld(qword_ptr(X))?;
        a.fcompp()?;
        a.fnstsw(ax)?;
        a.sahf()?;
        a.setb(cl)?;
        a.sete(dl)?;
        a.setp(dh)?;
        a.ret()
    });
    let f = m.main.unwrap();
    for (x, y) in cases {
        m.wf64(X, x);
        m.wf64(Y, y);
        m.call(f, &[]);
        let unordered = x.is_nan() || y.is_nan();
        assert_eq!(m.cpu.regs[EBX], u32::from(x > y), "{x} > {y}");
        assert_eq!(m.cpu.regs[ECX] & 0xff, u32::from(x < y || unordered), "{x} < {y}");
        assert_eq!(m.cpu.regs[EDX] & 0xff, u32::from(x == y || unordered), "{x} == {y}");
        assert_eq!(m.cpu.regs[EDX] >> 8 & 0xff, u32::from(unordered), "{x} ? {y}");
        assert_eq!(m.cpu.fpu_top, 0);
    }
}

#[test]
fn fcomi_and_fucomip_set_eflags() {
    let mut m = Machine::new();
    m.run(|a| {
        a.fld(qword_ptr(Y))?;
        a.fld(qword_ptr(X))?;
        a.fcomi(st0, st1)?;
        a.seta(bl)?;
        a.setb(bh)?;
        a.fucomip(st0, st1)?;
        a.sete(cl)?;
        a.setp(ch)?;
        a.fstp(st0)?;
        a.ret()
    });
    let f = m.main.unwrap();
    for (x, y) in [(1.0, 2.0), (2.0, 1.0), (3.0, 3.0), (0.0, f64::NAN)] {
        m.wf64(X, x);
        m.wf64(Y, y);
        m.call(f, &[]);
        let un = x.is_nan() || y.is_nan();
        assert_eq!(m.cpu.regs[EBX] & 0xffff, u32::from(x > y) | u32::from(x < y || un) << 8);
        assert_eq!(m.cpu.regs[ECX] & 0xffff, u32::from(x == y || un) | u32::from(un) << 8);
        assert_eq!(m.cpu.fpu_top, 0);
    }
}

#[test]
fn ftst_fxam_and_tags() {
    let classes = [
        (0.0, 0x4000),             // zero: C3
        (-0.0, 0x4200),            // zero, sign
        (5.0, 0x0400),             // normal: C2
        (-5.0, 0x0600),            // normal, sign
        (f64::INFINITY, 0x0500),   // infinity: C2 C0
        (f64::NAN, 0x0100),        // NaN: C0
        (1e-310, 0x4400),          // denormal: C3 C2
    ];
    let mut m = Machine::new();
    m.run(|a| {
        a.fld(qword_ptr(X))?;
        a.fxam()?;
        a.fnstsw(ax)?;
        a.mov(ebx, eax)?;
        a.ftst()?;
        a.fnstsw(ax)?;
        a.mov(ecx, eax)?;
        a.ffreep(st0)?;
        a.fxam()?; // st0 is now empty
        a.fnstsw(ax)?;
        a.mov(edx, eax)?;
        a.ret()
    });
    let f = m.main.unwrap();
    for (v, want) in classes {
        m.wf64(X, v);
        m.call(f, &[]);
        assert_eq!(m.cpu.regs[EBX] & 0x4700, want, "fxam {v}");
        let tst = m.cpu.regs[ECX] & 0x4500;
        let want_tst = if v.is_nan() {
            0x4500
        } else if v < 0.0 {
            0x0100
        } else if v == 0.0 {
            0x4000
        } else {
            0
        };
        assert_eq!(tst, want_tst, "ftst {v}");
        assert_eq!(m.cpu.regs[EDX] & 0x4500, 0x4100, "fxam on an empty register");
        assert_eq!(m.cpu.fpu_top, 0);
    }
}

#[test]
fn status_word_top_field_and_fninit() {
    let mut m = Machine::new();
    m.run(|a| {
        a.fld1()?;
        a.fld1()?;
        a.fnstsw(ax)?;
        a.mov(ebx, eax)?;
        a.fincstp()?;
        a.fnstsw(word_ptr(DATA))?;
        a.fdecstp()?;
        a.fstp(st0)?;
        a.fstp(st0)?;
        a.fld1()?;
        a.fninit()?;
        a.fnstsw(ax)?;
        a.fnstcw(word_ptr(DATA + 2))?;
        a.ret()
    });
    assert_eq!(m.cpu.regs[EBX] >> 11 & 7, 6);
    assert_eq!(m.r16(DATA) >> 11 & 7, 7);
    assert_eq!(m.cpu.regs[EAX] & 0xffff, 0);
    assert_eq!(m.r16(DATA + 2), 0x037f);
    assert_eq!(m.cpu.fpu_top, 0);
    assert_eq!(m.cpu.fpu_tags, 0);
}

#[test]
fn environment_save_and_restore() {
    let mut m = Machine::new();
    m.wf64(X, 2.5);
    m.run(|a| {
        a.fld1()?;
        a.fldz()?;
        a.fld(qword_ptr(X))?; // st0 = 2.5, st1 = 0, st2 = 1
        a.fnstenv(ptr(DATA + 0x40))?;
        a.fnstcw(word_ptr(DATA + 0x80))?; // exceptions now masked
        a.fldcw(word_ptr(DATA + 0x40))?;
        a.fnsave(ptr(DATA + 0x300))?;
        a.fnstsw(ax)?; // after fnsave: fninit state
        a.mov(ebx, eax)?;
        a.fld1()?; // disturb the stack
        a.frstor(ptr(DATA + 0x300))?;
        a.fstp(qword_ptr(OUT))?;
        a.fstp(qword_ptr(OUT + 8))?;
        a.fstp(qword_ptr(OUT + 16))?;
        a.fldenv(ptr(DATA + 0x40))?; // TOP = 5 and three valid registers again
        a.fnstsw(ax)?;
        a.ffree(st0)?;
        a.ffree(st1)?;
        a.ffree(st2)?;
        a.fincstp()?;
        a.fincstp()?;
        a.fincstp()?;
        a.ret()
    });
    // Control word, status word (TOP = 5) and tags: 2.5 valid, 0 zero, 1 valid.
    assert_eq!(m.r16(DATA + 0x40), 0x027f);
    assert_eq!(m.r16(DATA + 0x44) >> 11 & 7, 5);
    // Physical registers 7..0: valid, zero, valid, then five empty.
    assert_eq!(m.r16(DATA + 0x48), 0b00_01_00_11_11_11_11_11);
    assert_eq!(m.r16(DATA + 0x80), 0x027f | 0x3f);
    assert_eq!(m.r16(DATA + 0x300), 0x027f);
    assert_eq!(m.cpu.regs[EBX] & 0xffff, 0);
    assert_eq!([out(&m, 0), out(&m, 1), out(&m, 2)], [2.5, 0.0, 1.0]);
    assert_eq!(m.cpu.regs[EAX] >> 11 & 7, 5);
    assert_eq!(m.cpu.fpu_top, 0);
    assert_eq!(m.cpu.fpu_tags, 0);
    assert_eq!(m.cpu.fpu_control, 0x027f);
}

#[test]
fn extended_precision_memory_format() {
    let mut m = Machine::new();
    // 1.0 and -3.5 in the 80-bit format.
    m.w64(DATA, 0x8000_0000_0000_0000);
    m.w16(DATA + 8, 0x3fff);
    m.w64(DATA + 16, 0xe000_0000_0000_0000);
    m.w16(DATA + 24, 0xc000);
    m.run(|a| {
        a.fld(tword_ptr(DATA))?;
        a.fld(tword_ptr(DATA + 16))?;
        a.fmulp(st1, st0)?;
        a.fld(st0)?;
        a.fstp(tword_ptr(OUT))?;
        a.fstp(qword_ptr(OUT + 16))?;
        a.ret()
    });
    assert_eq!(m.rf64(OUT + 16), -3.5);
    assert_eq!(m.read(OUT, 10), m.read(DATA + 16, 10).to_vec().as_slice());
}

#[test]
fn f80_conversion_round_trips() {
    use super::super::helpers::{f64_to_f80, f80_to_f64};
    for v in [0.0, -0.0, 1.0, -2.5, 1e300, 1e-300, 5e-324, f64::MAX, f64::MIN_POSITIVE, f64::INFINITY] {
        assert_eq!(f80_to_f64(f64_to_f80(v)).to_bits(), v.to_bits(), "{v}");
    }
    assert!(f80_to_f64(f64_to_f80(f64::NAN)).is_nan());
    // An 80-bit value beyond the f64 range becomes infinity.
    let mut big = [0u8; 10];
    big[7] = 0x80;
    big[8] = 0xfe;
    big[9] = 0x7f;
    assert_eq!(f80_to_f64(big), f64::INFINITY);
}

#[test]
fn transcendental_helpers() {
    let mut m = Machine::new();
    m.wf64(X, 0.5);
    m.wf64(Y, 3.0);
    m.run(|a| {
        a.fld(qword_ptr(X))?;
        a.fsin()?;
        a.fstp(qword_ptr(OUT))?;
        a.fld(qword_ptr(X))?;
        a.fcos()?;
        a.fstp(qword_ptr(OUT + 8))?;
        a.fld(qword_ptr(X))?;
        a.fsincos()?; // st0 = cos, st1 = sin
        a.fstp(qword_ptr(OUT + 16))?;
        a.fstp(qword_ptr(OUT + 24))?;
        a.fld(qword_ptr(X))?;
        a.fptan()?; // st0 = 1, st1 = tan
        a.fstp(qword_ptr(OUT + 32))?;
        a.fstp(qword_ptr(OUT + 40))?;
        a.fld(qword_ptr(Y))?; // y
        a.fld(qword_ptr(X))?; // x
        a.fpatan()?; // atan2(y, x)
        a.fstp(qword_ptr(OUT + 48))?;
        a.fld(qword_ptr(Y))?;
        a.fld(qword_ptr(X))?;
        a.fyl2x()?; // 3 * log2(0.5)
        a.fstp(qword_ptr(OUT + 56))?;
        a.fld(qword_ptr(X))?;
        a.f2xm1()?;
        a.fstp(qword_ptr(OUT + 64))?;
        a.fld(qword_ptr(Y))?;
        a.fld(qword_ptr(X))?;
        a.fscale()?; // 0.5 * 2^3
        a.fstp(qword_ptr(OUT + 72))?;
        a.fstp(st0)?;
        a.fld(qword_ptr(X))?;
        a.fld(qword_ptr(Y))?;
        a.fld(qword_ptr(Y))?;
        a.fadd(qword_ptr(Y))?;
        a.fadd(qword_ptr(Y))?;
        a.fadd(qword_ptr(X))?; // st0 = 9.5, st1 = 3
        a.fprem()?; // 9.5 rem 3 = 0.5, quotient 3
        a.fnstsw(ax)?;
        a.fstp(qword_ptr(OUT + 80))?;
        a.fstp(st0)?;
        a.fstp(st0)?;
        a.ret()
    });
    let x: f64 = 0.5;
    assert_eq!(out(&m, 0), x.sin());
    assert_eq!(out(&m, 1), x.cos());
    assert_eq!([out(&m, 2), out(&m, 3)], [x.cos(), x.sin()]);
    assert_eq!([out(&m, 4), out(&m, 5)], [1.0, x.tan()]);
    assert_eq!(out(&m, 6), 3.0f64.atan2(0.5));
    assert_eq!(out(&m, 7), -3.0);
    assert!((out(&m, 8) - (2f64.sqrt() - 1.0)).abs() < 1e-15);
    assert_eq!(out(&m, 9), 4.0);
    assert_eq!(out(&m, 10), 0.5);
    // Quotient 3 = 0b011: C1 = Q0 = 1, C3 = Q1 = 1, C0 = Q2 = 0, C2 = 0.
    assert_eq!(m.cpu.regs[EAX] & 0x4700, 0x4200);
    assert_eq!(m.cpu.fpu_top, 0);
}

#[test]
fn fcmov_and_ffree() {
    let mut m = Machine::new();
    m.wf64(X, 1.0);
    m.wf64(Y, 2.0);
    m.run(|a| {
        a.fld(qword_ptr(Y))?;
        a.fld(qword_ptr(X))?;
        a.cmp(eax, ebx)?;
        a.fcmovb(st0, st1)?; // eax < ebx: st0 = 2
        a.fstp(qword_ptr(OUT))?;
        a.fstp(qword_ptr(OUT + 8))?;
        a.ret()
    });
    assert_eq!(out(&m, 0), 1.0, "0 < 0 is false");
    let f = m.main.unwrap();
    m.cpu.regs[EAX] = 1;
    m.cpu.regs[EBX] = 2;
    m.call(f, &[]);
    assert_eq!(out(&m, 0), 2.0);
    assert_eq!(m.cpu.regs[ESP], STACK_TOP);
}
